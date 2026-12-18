package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

const (
	// The PIX QR code comes as a base64 image inside one event line.
	maxEventLineBytes     = 4 * 1024 * 1024
	initialLineBufferSize = 64 * 1024
	// Exit code reported when the CLI could not even be started.
	exitCodeNotStarted = -1
)

// eventStream writes Server-Sent Events to one browser. If the browser goes away, the
// flow keeps running and the remaining events are dropped.
type eventStream struct {
	writer       http.ResponseWriter
	controller   *http.ResponseController
	writeTimeout time.Duration
	log          *slog.Logger
	isClientGone bool
}

func openEventStream(w http.ResponseWriter, writeTimeout time.Duration) (*eventStream, error) {
	if _, ok := w.(http.Flusher); !ok {
		return nil, errors.New("response writer does not support streaming")
	}
	return &eventStream{writer: w, controller: http.NewResponseController(w), writeTimeout: writeTimeout}, nil
}

func (s *eventStream) open(log *slog.Logger) {
	s.log = log
	s.writer.Header().Set("Content-Type", "text/event-stream")
	s.writer.Header().Set("Cache-Control", "no-store")
}

func (s *eventStream) send(event map[string]any) {
	if s.isClientGone {
		return
	}
	payload, err := json.Marshal(event)
	if err != nil {
		s.log.Error("failed to encode event for the browser", "event", event["event"], "error", err)
		return
	}
	if err := s.write(payload); err != nil {
		s.isClientGone = true
		s.log.Info("event stream closed; the order keeps running", "error", err)
	}
}

func (s *eventStream) write(payload []byte) error {
	if err := s.controller.SetWriteDeadline(time.Now().Add(s.writeTimeout)); err != nil && !errors.Is(err, http.ErrNotSupported) {
		return err
	}
	if _, err := fmt.Fprintf(s.writer, "data: %s\n\n", payload); err != nil {
		return err
	}
	if err := s.controller.Flush(); err != nil {
		return err
	}
	if err := s.controller.SetWriteDeadline(time.Time{}); !errors.Is(err, http.ErrNotSupported) {
		return err
	}
	return nil
}

// cliCall is one run of pix-cli or crypto-cli.
type cliCall struct {
	binary string
	args   []string
	// extraEnv carries values that must not show up in the process list, like a PIX key.
	extraEnv []string
	input    string
}

// runCLI starts a CLI, passes every JSON event it prints to onEvent and returns its exit
// code. The CLI's own logs go straight to our stderr, tagged with the same request id.
func (a *app) runCLI(ctx context.Context, flow *flowContext, call cliCall, onEvent func(map[string]any)) int {
	if flow.hasStorageError {
		return exitCodeNotStarted
	}
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	log := flow.log.With("cli", call.binary, "command", call.args[0])
	cmd := exec.CommandContext(ctx, filepath.Join(a.cfg.binDir, call.binary), call.args...)
	cmd.Env = cliEnvironment(call.binary, flow.requestID)
	cmd.Env = append(cmd.Env, "WARPPAY_PIX_SANDBOX="+strconv.FormatBool(a.cfg.pixSandbox),
		"POLYGON_CHAIN_ID="+strconv.FormatInt(a.cfg.polygonChainID, 10))
	cmd.Env = append(cmd.Env, call.extraEnv...)
	cmd.Stderr = os.Stderr
	if call.input != "" {
		cmd.Stdin = strings.NewReader(call.input)
	}

	stdout, err := cmd.StdoutPipe()
	if err != nil {
		log.Error("failed to open CLI stdout", "error", err)
		return exitCodeNotStarted
	}
	var broadcastAck io.WriteCloser
	if call.binary == "crypto-cli" && call.args[0] == "send-usdt" {
		broadcastAck, err = cmd.StdinPipe()
		if err != nil {
			log.Error("failed to open broadcast acknowledgement pipe", "error", err)
			return exitCodeNotStarted
		}
	}
	if err := cmd.Start(); err != nil {
		log.Error("failed to start CLI", "path", cmd.Path, "error", err)
		return exitCodeNotStarted
	}

	scanner := bufio.NewScanner(stdout)
	scanner.Buffer(make([]byte, 0, initialLineBufferSize), maxEventLineBytes)
	for scanner.Scan() {
		event, err := decodeEvent(scanner.Bytes())
		if err != nil {
			log.Warn("ignoring a CLI output line that is not a JSON object", "error", err)
			continue
		}
		onEvent(event)
		if flow.hasStorageError {
			cancel()
			break
		}
		if broadcastAck != nil && event["event"] == "tx_prepared" {
			if err := acknowledgeBroadcast(broadcastAck, event); err != nil {
				log.Error("failed to acknowledge saved transaction", "error", err)
				cancel()
				break
			}
		}
	}
	if err := scanner.Err(); err != nil {
		log.Error("failed to read CLI output; stopping it", "error", err)
		if killErr := cmd.Process.Kill(); killErr != nil {
			log.Error("failed to stop CLI", "error", killErr)
		}
	}

	waitErr := cmd.Wait()
	exitCode := cmd.ProcessState.ExitCode()
	var exitErr *exec.ExitError
	if waitErr != nil && !errors.As(waitErr, &exitErr) {
		log.Error("CLI did not finish cleanly", "error", waitErr)
	}
	log.Info("CLI finished", "exit_code", exitCode)
	return exitCode
}

func acknowledgeBroadcast(pipe io.WriteCloser, event map[string]any) error {
	hash, ok := event["tx_hash"].(string)
	if !ok || !txHashPattern.MatchString(hash) {
		return errors.Join(errors.New("prepared transaction is missing a valid hash"), pipe.Close())
	}
	_, err := fmt.Fprintf(pipe, "broadcast %s\n", hash)
	return errors.Join(err, pipe.Close())
}

func cliEnvironment(binary, requestID string) []string {
	keys := []string{"PATH", "RUST_LOG", "RUST_BACKTRACE", "RUST_LIB_BACKTRACE", "PROVIDER_HTTP_TIMEOUT_MS"}
	switch binary {
	case "pix-cli":
		keys = append(keys, "ABACATEPAY_API_KEY", "ABACATEPAY_BASE_URL", "PIX_RETRY_ATTEMPTS", "PIX_RETRY_BACKOFF_MS")
	case "crypto-cli":
		keys = append(keys, "ALCHEMY_RPC_URL_POLYGON", "WALLET_PRIVATE_KEY", "USDT_CONTRACT_ADDRESS_POLYGON",
			"COINGECKO_RATE_URL", "WARPPAY_POLYGON_LOG_BATCH_BLOCKS")
	}
	environment := []string{"WARPPAY_MANAGED_PROCESS=1", "WARPPAY_REQUEST_ID=" + requestID}
	for _, name := range keys {
		if value, exists := os.LookupEnv(name); exists {
			environment = append(environment, name+"="+value)
		}
	}
	return environment
}

// decodeEvent keeps numbers as json.Number, so large token amounts are never rounded
// through float64 on their way to the browser.
func decodeEvent(line []byte) (map[string]any, error) {
	decoder := json.NewDecoder(bytes.NewReader(line))
	decoder.UseNumber()
	var event map[string]any
	if err := decoder.Decode(&event); err != nil {
		return nil, err
	}
	if event == nil {
		return nil, errors.New("event is JSON null")
	}
	var extra json.RawMessage
	if err := decoder.Decode(&extra); !errors.Is(err, io.EOF) {
		return nil, errors.New("expected exactly one CLI event")
	}
	return event, nil
}
