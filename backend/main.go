package main

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

const (
	httpReadTimeout        = 10 * time.Second
	polygonMainnetChainID  = 137
	polygonAmoyChainID     = 80002
	maxSafeJSONInteger     = 1<<53 - 1
	minPixExpirySeconds    = 300
	minProviderPayoutCents = 100
)

type config struct {
	listenAddr     string
	binDir         string
	frontendDir    string
	stateDir       string
	profile        string
	explorerTxURL  string
	feeCents       int64
	minPayoutCents int64
	maxAmountCents int64
	confirmations  int64
	polygonChainID int64
	depositTagMax  uint64
	maxOpenFlows   int64
	// Every time limit is a whole number of seconds (or ms), passed as-is to the CLIs.
	pixExpiresSecs          int64
	payoutTimeoutSecs       int64
	broadcastTimeoutSecs    int64
	depositTimeoutSecs      int64
	confirmationTimeoutSecs int64
	maxFlowSecs             int64
	pollIntervalMs          int64
	streamWriteTimeoutMs    int64
	pixSandbox              bool
	logLevel                slog.Level
}

func main() {
	cfg, err := loadConfig()
	if err != nil {
		slog.New(stackHandler{slog.NewJSONHandler(os.Stderr, nil)}).Error("invalid configuration", "error", err)
		os.Exit(1)
	}
	slog.SetDefault(slog.New(stackHandler{slog.NewJSONHandler(os.Stderr, &slog.HandlerOptions{
		Level:     cfg.logLevel,
		AddSource: true,
	})}))

	orders, lock, err := openOrderStore(cfg.stateDir)
	if err != nil {
		slog.Error("could not open order store", "error", err)
		os.Exit(1)
	}
	if err := checkStateIsPrivate(cfg); err != nil {
		slog.Error("invalid file serving configuration", "error", errors.Join(err, lock.Close()))
		os.Exit(1)
	}
	app := newApp(cfg, orders)
	mux := http.NewServeMux()
	mux.HandleFunc("POST /api/buy", app.handleBuy)
	mux.HandleFunc("POST /api/sell", app.handleSell)
	mux.HandleFunc("GET /api/config", app.handleConfig)
	mux.HandleFunc("GET /api/order", app.handleOrder)
	mux.HandleFunc("POST /api/order/reconcile", app.handleReconcile)
	mux.Handle("GET /", http.FileServer(http.Dir(cfg.frontendDir)))

	server := &http.Server{
		Addr: cfg.listenAddr, Handler: requireLocalHost(mux), ReadTimeout: httpReadTimeout,
		WriteTimeout: cfg.streamWriteTimeout(),
	}
	slog.Info("WarpPay backend listening", "addr", cfg.listenAddr, "pix_sandbox", cfg.pixSandbox)
	if err := server.ListenAndServe(); err != nil {
		slog.Error("server stopped", "error", errors.Join(err, lock.Close()))
		os.Exit(1)
	}
}

// loadConfig reads every setting from the environment and reports all problems at once.
func loadConfig() (config, error) {
	var problems []error
	text := func(name string) string {
		value := os.Getenv(name)
		if value == "" {
			problems = append(problems, fmt.Errorf("%s is not set", name))
		}
		return value
	}
	number := func(name string) int64 {
		value, err := strconv.ParseInt(text(name), 10, 64)
		if err != nil || value < 1 {
			problems = append(problems, fmt.Errorf("%s must be a positive integer", name))
		}
		return value
	}

	cfg := config{
		listenAddr:              text("WARPPAY_LISTEN_ADDR"),
		binDir:                  text("WARPPAY_BIN_DIR"),
		frontendDir:             text("WARPPAY_FRONTEND_DIR"),
		stateDir:                text("WARPPAY_STATE_DIR"),
		explorerTxURL:           text("WARPPAY_EXPLORER_TX_URL"),
		feeCents:                number("WARPPAY_FEE_CENTS"),
		minPayoutCents:          number("WARPPAY_MIN_PAYOUT_CENTS"),
		maxAmountCents:          number("WARPPAY_MAX_AMOUNT_CENTS"),
		confirmations:           number("WARPPAY_CONFIRMATIONS"),
		polygonChainID:          number("POLYGON_CHAIN_ID"),
		depositTagMax:           uint64(number("WARPPAY_DEPOSIT_TAG_MAX")),
		maxOpenFlows:            number("WARPPAY_MAX_OPEN_FLOWS"),
		pixExpiresSecs:          number("WARPPAY_PIX_EXPIRES_SECS"),
		payoutTimeoutSecs:       number("WARPPAY_PAYOUT_TIMEOUT_SECS"),
		broadcastTimeoutSecs:    number("WARPPAY_BROADCAST_TIMEOUT_SECS"),
		depositTimeoutSecs:      number("WARPPAY_DEPOSIT_TIMEOUT_SECS"),
		confirmationTimeoutSecs: number("WARPPAY_CONFIRMATION_TIMEOUT_SECS"),
		maxFlowSecs:             number("WARPPAY_MAX_FLOW_SECS"),
		pollIntervalMs:          number("WARPPAY_POLL_INTERVAL_MS"),
		streamWriteTimeoutMs:    number("WARPPAY_STREAM_WRITE_TIMEOUT_MS"),
	}

	sandbox, err := strconv.ParseBool(text("WARPPAY_PIX_SANDBOX"))
	if err != nil {
		problems = append(problems, errors.New("WARPPAY_PIX_SANDBOX must be true or false"))
	}
	cfg.pixSandbox = sandbox
	cfg.profile = settlementProfile(cfg.confirmations)
	if err := cfg.logLevel.UnmarshalText([]byte(text("WARPPAY_LOG_LEVEL"))); err != nil {
		problems = append(problems, errors.New("WARPPAY_LOG_LEVEL must be debug, info, warn or error"))
	}
	problems = append(problems, checkConfigConsistency(cfg)...)
	return cfg, errors.Join(problems...)
}

func settlementProfile(confirmations int64) string {
	settings := []string{
		os.Getenv("ABACATEPAY_API_KEY"), os.Getenv("ABACATEPAY_BASE_URL"),
		os.Getenv("ALCHEMY_RPC_URL_POLYGON"), os.Getenv("WALLET_PRIVATE_KEY"),
		os.Getenv("USDT_CONTRACT_ADDRESS_POLYGON"),
		strconv.FormatInt(confirmations, 10),
	}
	digest := sha256.Sum256([]byte(strings.Join(settings, "\x00")))
	return hex.EncodeToString(digest[:])
}

func checkStateIsPrivate(cfg config) error {
	stateDir, err := filepath.EvalSymlinks(cfg.stateDir)
	if err != nil {
		return fmt.Errorf("resolve order state directory: %w", err)
	}
	staticDir, err := filepath.EvalSymlinks(cfg.frontendDir)
	if err != nil {
		return fmt.Errorf("resolve frontend directory: %w", err)
	}
	stateDir, err = filepath.Abs(stateDir)
	if err != nil {
		return fmt.Errorf("resolve absolute state directory: %w", err)
	}
	staticDir, err = filepath.Abs(staticDir)
	if err != nil {
		return fmt.Errorf("resolve absolute frontend directory: %w", err)
	}
	if stateDir == staticDir || strings.HasPrefix(stateDir, staticDir+string(filepath.Separator)) || staticDir == string(filepath.Separator) {
		return errors.New("order state must stay outside the frontend directory")
	}
	return nil
}

// checkConfigConsistency catches settings that are valid alone but dangerous together.
func checkConfigConsistency(cfg config) []error {
	var problems []error
	if host, _, err := net.SplitHostPort(cfg.listenAddr); err != nil || !net.ParseIP(host).IsLoopback() {
		problems = append(problems, errors.New("WARPPAY_LISTEN_ADDR must use a loopback IP and port"))
	}
	if link, err := url.Parse(cfg.explorerTxURL); err != nil || link.Scheme != "https" || link.Host == "" ||
		link.User != nil || link.RawQuery != "" || link.Fragment != "" || !strings.HasSuffix(link.Path, "/") {
		problems = append(problems, errors.New("WARPPAY_EXPLORER_TX_URL must be an HTTPS base URL ending in /"))
	}
	if (cfg.pixSandbox && cfg.polygonChainID != polygonAmoyChainID) || (!cfg.pixSandbox && cfg.polygonChainID != polygonMainnetChainID) {
		problems = append(problems, errors.New(
			"WARPPAY_PIX_SANDBOX must be true on a testnet POLYGON_CHAIN_ID (Amoy 80002) and false on mainnet (137)"))
	}
	maxSeconds := int64(math.MaxInt64 / time.Second)
	maxMilliseconds := int64(math.MaxInt64 / time.Millisecond)
	if cfg.maxFlowSecs > maxSeconds || cfg.streamWriteTimeoutMs > maxMilliseconds || cfg.pollIntervalMs > maxMilliseconds ||
		cfg.pixExpiresSecs > maxSeconds || cfg.depositTimeoutSecs > maxSeconds || cfg.confirmationTimeoutSecs > maxSeconds ||
		cfg.payoutTimeoutSecs > maxSeconds || cfg.broadcastTimeoutSecs > maxSeconds {
		problems = append(problems, errors.New("configured durations exceed the supported range"))
	} else if sellBudget := cfg.depositTimeoutSecs + 2*cfg.confirmationTimeoutSecs + cfg.payoutTimeoutSecs; cfg.pixExpiresSecs < minPixExpirySeconds || cfg.pixExpiresSecs > math.MaxUint32 ||
		cfg.maxFlowSecs <= sellBudget || cfg.maxFlowSecs <= cfg.pixExpiresSecs+cfg.broadcastTimeoutSecs {
		problems = append(problems, errors.New(
			"WARPPAY_MAX_FLOW_SECS must exceed the full buy or sell duration and PIX expiry must fit the provider's range"))
	}
	if cfg.maxAmountCents > maxSafeJSONInteger || cfg.feeCents > maxSafeJSONInteger-cfg.maxAmountCents ||
		cfg.feeCents >= cfg.maxAmountCents || cfg.minPayoutCents > cfg.maxAmountCents-cfg.feeCents || cfg.minPayoutCents < minProviderPayoutCents {
		problems = append(problems, errors.New("fee and amount limits leave no valid payout or exceed the browser's integer range"))
	}
	if cfg.maxOpenFlows > math.MaxUint16 {
		problems = append(problems, errors.New("WARPPAY_MAX_OPEN_FLOWS exceeds the supported range"))
	}
	return problems
}

func (cfg config) streamWriteTimeout() time.Duration {
	return time.Duration(cfg.streamWriteTimeoutMs) * time.Millisecond
}

func requireLocalHost(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		host, _, err := net.SplitHostPort(r.Host)
		if err != nil {
			host = r.Host
		}
		if host != "localhost" && !net.ParseIP(host).IsLoopback() {
			http.Error(w, "local requests only", http.StatusForbidden)
			return
		}
		next.ServeHTTP(w, r)
	})
}

func seconds(count int64) time.Duration {
	return time.Duration(count) * time.Second
}
