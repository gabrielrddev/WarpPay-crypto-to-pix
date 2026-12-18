// WarpPay backend: runs the two Rust CLIs as child processes and streams their events to
// the browser as Server-Sent Events, stamping each one with elapsed_ms.
//
//	POST /api/buy    {"amount_cents", "to_address"}                  PIX in  -> USDT out
//	POST /api/sell   {"amount_cents", "pix_key", "pix_key_type"}     USDT in -> PIX out
//	GET  /api/config                                                 fee and limits for the UI
//
// Secrets never pass through here: each CLI reads its own from the environment.
// The CLIs' output contract (events and exit codes) is described at the top of each main.rs.
package main

import (
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"strconv"
	"strings"
	"time"
)

const (
	// Guards against slow-header clients; there is no write timeout because streams are long.
	readHeaderTimeout     = 10 * time.Second
	polygonMainnetChainID = 137
)

type config struct {
	listenAddr     string
	binDir         string
	frontendDir    string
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
	pixSandbox              bool
	logLevel                slog.Level
}

func main() {
	cfg, err := loadConfig()
	if err != nil {
		slog.New(slog.NewJSONHandler(os.Stderr, nil)).Error("invalid configuration", "error", err)
		os.Exit(1)
	}
	slog.SetDefault(slog.New(slog.NewJSONHandler(os.Stderr, &slog.HandlerOptions{
		Level:     cfg.logLevel,
		AddSource: true,
	})))

	app := newApp(cfg)
	mux := http.NewServeMux()
	mux.HandleFunc("POST /api/buy", app.handleBuy)
	mux.HandleFunc("POST /api/sell", app.handleSell)
	mux.HandleFunc("GET /api/config", app.handleConfig)
	mux.Handle("GET /", http.FileServer(http.Dir(cfg.frontendDir)))

	server := &http.Server{Addr: cfg.listenAddr, Handler: mux, ReadHeaderTimeout: readHeaderTimeout}
	slog.Info("WarpPay backend listening", "addr", cfg.listenAddr, "pix_sandbox", cfg.pixSandbox)
	if err := server.ListenAndServe(); err != nil {
		slog.Error("server stopped", "error", err)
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
	}

	sandbox, err := strconv.ParseBool(text("WARPPAY_PIX_SANDBOX"))
	if err != nil {
		problems = append(problems, errors.New("WARPPAY_PIX_SANDBOX must be true or false"))
	}
	cfg.pixSandbox = sandbox
	if err := cfg.logLevel.UnmarshalText([]byte(text("WARPPAY_LOG_LEVEL"))); err != nil {
		problems = append(problems, errors.New("WARPPAY_LOG_LEVEL must be debug, info, warn or error"))
	}
	problems = append(problems, checkConfigConsistency(cfg)...)
	return cfg, errors.Join(problems...)
}

// checkConfigConsistency catches settings that are valid alone but dangerous together.
func checkConfigConsistency(cfg config) []error {
	var problems []error
	if !strings.HasSuffix(cfg.explorerTxURL, "/") {
		problems = append(problems, errors.New("WARPPAY_EXPLORER_TX_URL must end with /"))
	}
	// Simulated PIX must pair with test tokens and real PIX with real USDT; any mix trades
	// real money for play money in one direction.
	isTestnet := cfg.polygonChainID != polygonMainnetChainID
	if cfg.pixSandbox != isTestnet {
		problems = append(problems, errors.New(
			"WARPPAY_PIX_SANDBOX must be true on a testnet POLYGON_CHAIN_ID and false on mainnet (137)"))
	}
	// A sell runs: deposit window, confirmations, payout. The whole order must fit.
	sellBudget := cfg.depositTimeoutSecs + cfg.confirmationTimeoutSecs + cfg.payoutTimeoutSecs
	if cfg.maxFlowSecs <= sellBudget || cfg.maxFlowSecs <= cfg.pixExpiresSecs+cfg.broadcastTimeoutSecs {
		problems = append(problems, errors.New(
			"WARPPAY_MAX_FLOW_SECS must be longer than every step of a buy or a sell together"))
	}
	return problems
}

func seconds(count int64) time.Duration {
	return time.Duration(count) * time.Second
}
