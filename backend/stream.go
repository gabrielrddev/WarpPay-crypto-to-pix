package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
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
	flusher      http.Flusher
	startedAt    time.Time
	log          *slog.Logger
	isClientGone bool
}

func openEventStream(w http.ResponseWriter, log *slog.Logger) (*eventStream, error) {
	flusher, ok := w.(http.Flusher)
	if !ok {
		return nil, errors.New("response writer does not support streaming")
	}
	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("Cache-Control", "no-cache")
	flusher.Flush()
	return &eventStream{writer: w, flusher: flusher, startedAt: time.Now(), log: log}, nil
}

func (s *eventStream) send(event map[string]any) {
	if s.isClientGone {
		return
	}
	event["elapsed_ms"] = time.Since(s.startedAt).Milliseconds()
	payload, err := json.Marshal(event)
	if err != nil {
		s.log.Error("failed to encode event for the browser", "event", event["event"], "error", err)
		return
	}
	if _, err := fmt.Fprintf(s.writer, "data: %s\n\n", payload); err != nil {
		s.isClientGone = true
		s.log.Info("browser disconnected; the flow keeps running", "error", err)
		return
	}
	s.flusher.Flush()
}

// cliCall is one run of pix-cli or crypto-cli.
type cliCall struct {
	binary string
	args   []string
	// extraEnv carries values that must not show up in the process list, like a PIX key.
	extraEnv []string
}

// runCLI starts a CLI, passes every JSON event it prints to onEvent and returns its exit
// code. The CLI's own logs go straight to our stderr, tagged with the same request id.
func (a *app) runCLI(ctx context.Context, flow flowContext, call cliCall, onEvent func(map[string]any)) int {
	log := flow.log.With("cli", call.binary, "command", call.args[0])
	cmd := exec.CommandContext(ctx, filepath.Join(a.cfg.binDir, call.binary), call.args...)
	cmd.Env = append(os.Environ(), "WARPPAY_REQUEST_ID="+flow.requestID)
	cmd.Env = append(cmd.Env, call.extraEnv...)
	cmd.Stderr = os.Stderr

	stdout, err := cmd.StdoutPipe()
	if err != nil {
		log.Error("failed to open CLI stdout", "error", err)
		return exitCodeNotStarted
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
	return event, nil
}
