package main

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"mime"
	"net/http"
	"regexp"
	"strconv"
	"sync"
)

const (
	maxRequestBodyBytes = 4 * 1024
	requestIDBytes      = 12
	// The CLIs exit with 3 when a charge expires or a deposit never arrives.
	exitCodeExpired = 3
)

var (
	evmAddressPattern = regexp.MustCompile(`^0x[0-9a-fA-F]{40}$`)

	// Event fields copied onto the receipt the browser shows at the end.
	receiptKeys = []string{
		"exchange_rate", "rate_source", "amount_usdt", "amount_usdt_base_units",
		"tx_hash", "confirmations", "block_number", "confirmed_at",
		"receive_address", "expected_usdt", "received_usdt_base_units", "payout_id",
	}

	// What the browser sees when a step fails. The details are in the CLI's logs.
	failureMessages = map[string]string{
		"pix":    "The PIX provider could not complete this step.",
		"crypto": "The blockchain step could not be completed.",
	}
)

type app struct {
	cfg      config
	deposits *depositReservations
	// Caps concurrent orders: each one holds a child process and polls providers.
	flowSlots chan struct{}
	// ponytail: one USDT send at a time, so two buys never race for the hot wallet's nonce
	// or balance; a nonce manager would allow parallel sends if throughput matters.
	usdtSendMu sync.Mutex
}

func newApp(cfg config) *app {
	return &app{
		cfg:       cfg,
		deposits:  newDepositReservations(cfg.depositTagMax, seconds(cfg.depositTimeoutSecs)),
		flowSlots: make(chan struct{}, cfg.maxOpenFlows),
	}
}

// flowContext ties every log line and CLI run of one order together.
type flowContext struct {
	requestID string
	log       *slog.Logger
	stream    *eventStream
	receipt   map[string]any
}

type buyRequest struct {
	AmountCents int64  `json:"amount_cents"`
	ToAddress   string `json:"to_address"`
}

type sellRequest struct {
	AmountCents int64  `json:"amount_cents"`
	PixKey      string `json:"pix_key"`
	PixKeyType  string `json:"pix_key_type"`
}

func (a *app) handleConfig(w http.ResponseWriter, _ *http.Request) {
	w.Header().Set("Content-Type", "application/json")
	err := json.NewEncoder(w).Encode(map[string]any{
		"fee_cents":        a.cfg.feeCents,
		"min_payout_cents": a.cfg.minPayoutCents,
		"max_amount_cents": a.cfg.maxAmountCents,
		"explorer_tx_url":  a.cfg.explorerTxURL,
	})
	if err != nil {
		slog.Error("failed to write config response", "error", err)
	}
}

// handleBuy: charge amount + fee over PIX, then send USDT worth the amount.
func (a *app) handleBuy(w http.ResponseWriter, r *http.Request) {
	flow, ok := a.startFlow(w, "buy")
	if !ok {
		return
	}
	var req buyRequest
	if err := decodeBody(w, r, &req); err != nil {
		flow.reject("invalid request body", err)
		return
	}
	if err := a.validateBuy(req); err != nil {
		flow.reject(err.Error(), err)
		return
	}
	if !a.takeFlowSlot(flow) {
		return
	}
	defer a.releaseFlowSlot()
	ctx, cancel := a.detachedContext(r)
	defer cancel()

	pixTotal := req.AmountCents + a.cfg.feeCents
	flow.receipt = map[string]any{"flow": "buy", "fee_cents": a.cfg.feeCents, "net_brl_cents": req.AmountCents, "pix_total_cents": pixTotal}
	flow.stream.send(map[string]any{"stage": "backend", "event": "quote", "net_cents": req.AmountCents, "fee_cents": a.cfg.feeCents, "pix_total_cents": pixTotal})
	flow.log.Info("buy started", "net_brl_cents", req.AmountCents, "pix_total_cents", pixTotal, "to_address", req.ToAddress)

	pixArgs := []string{
		"create-and-watch", "--amount-cents", itoa(pixTotal), "--external-id", flow.requestID,
		"--expires-in-secs", itoa(a.cfg.pixExpiresSecs), "--poll-interval-ms", itoa(a.cfg.pollIntervalMs),
	}
	if a.cfg.pixSandbox {
		pixArgs = append(pixArgs, "--sandbox")
	}
	isPaid := false
	pixExit := a.runCLI(ctx, flow, cliCall{binary: "pix-cli", args: pixArgs}, func(event map[string]any) {
		flow.relay("pix", event)
		if event["event"] == "payment_confirmed" {
			isPaid = true
		}
	})
	if !isPaid {
		flow.stop(stopReason(pixExit, "expired", "pix_error"))
		return
	}

	cryptoExit := a.sendUSDT(ctx, flow, req)
	if cryptoExit != 0 {
		flow.log.Error("PIX was paid but the USDT was not delivered; needs manual follow-up",
			"exit_code", cryptoExit, "net_brl_cents", req.AmountCents, "tx_hash", flow.receipt["tx_hash"])
	}
	flow.finish(cryptoExit == 0)
}

// handleSell: quote the amount in USDT, wait for that exact deposit, then pay
// amount - fee over PIX.
func (a *app) handleSell(w http.ResponseWriter, r *http.Request) {
	flow, ok := a.startFlow(w, "sell")
	if !ok {
		return
	}
	var req sellRequest
	if err := decodeBody(w, r, &req); err != nil {
		flow.reject("invalid request body", err)
		return
	}
	if err := a.validateSell(req); err != nil {
		flow.reject(err.Error(), err)
		return
	}
	if !a.takeFlowSlot(flow) {
		return
	}
	defer a.releaseFlowSlot()
	ctx, cancel := a.detachedContext(r)
	defer cancel()

	payout := req.AmountCents - a.cfg.feeCents
	flow.receipt = map[string]any{"flow": "sell", "fee_cents": a.cfg.feeCents, "gross_brl_cents": req.AmountCents, "payout_cents": payout}
	flow.stream.send(map[string]any{"stage": "backend", "event": "quote", "gross_brl_cents": req.AmountCents, "fee_cents": a.cfg.feeCents, "payout_cents": payout})
	flow.log.Info("sell started", "gross_brl_cents", req.AmountCents, "payout_cents", payout, "pix_key_type", req.PixKeyType)

	expectedUnits, ok := a.reserveDeposit(ctx, flow, req.AmountCents)
	if !ok {
		return
	}
	defer a.deposits.release(expectedUnits)

	if !a.waitForDeposit(ctx, flow, expectedUnits) {
		return
	}

	payoutCall := cliCall{
		binary: "pix-cli",
		args: []string{
			"payout", "--amount-cents", itoa(payout), "--pix-key-type", req.PixKeyType, "--external-id", flow.requestID,
			"--timeout-secs", itoa(a.cfg.payoutTimeoutSecs), "--poll-interval-ms", itoa(a.cfg.pollIntervalMs),
		},
		extraEnv: []string{"PAYOUT_PIX_KEY=" + req.PixKey},
	}
	payoutExit := a.runCLI(ctx, flow, payoutCall, func(event map[string]any) {
		flow.relay("pix", event)
	})
	if payoutExit != 0 {
		flow.log.Error("USDT was received but the PIX payout did not complete; needs manual follow-up",
			"exit_code", payoutExit, "payout_cents", payout, "deposit_tx_hash", flow.receipt["tx_hash"], "payout_id", flow.receipt["payout_id"])
	}
	flow.finish(payoutExit == 0)
}

// reserveDeposit quotes the BRL amount in USDT units and reserves an exact amount near
// that quote that no other open order is waiting for.
func (a *app) reserveDeposit(ctx context.Context, flow flowContext, amountCents int64) (uint64, bool) {
	quoted := ""
	quoteArgs := []string{"quote-usdt", "--amount-brl-cents", itoa(amountCents)}
	quoteExit := a.runCLI(ctx, flow, cliCall{binary: "crypto-cli", args: quoteArgs}, func(event map[string]any) {
		if event["event"] == "usdt_quoted" {
			flow.capture(event)
			quoted, _ = event["quoted_usdt_base_units"].(string)
			return
		}
		flow.relay("crypto", event)
	})
	quotedUnits, err := strconv.ParseUint(quoted, 10, 64)
	if quoteExit != 0 || err != nil {
		flow.log.Error("could not quote the deposit", "exit_code", quoteExit, "quoted", quoted, "error", err)
		flow.stop("quote_error")
		return 0, false
	}

	expectedUnits, err := a.deposits.reserve(quotedUnits)
	if err != nil {
		flow.log.Warn("no free deposit amount", "quoted_units", quotedUnits, "error", err)
		flow.stop("too_many_open_orders")
		return 0, false
	}
	flow.log.Info("deposit amount reserved", "quoted_units", quotedUnits, "expected_units", expectedUnits)
	return expectedUnits, true
}

func (a *app) waitForDeposit(ctx context.Context, flow flowContext, expectedUnits uint64) bool {
	watchArgs := []string{
		"watch-usdt",
		"--expected-base-units", strconv.FormatUint(expectedUnits, 10),
		"--confirmations", itoa(a.cfg.confirmations),
		"--deposit-timeout-secs", itoa(a.cfg.depositTimeoutSecs),
		"--confirmation-timeout-secs", itoa(a.cfg.confirmationTimeoutSecs),
		"--poll-interval-ms", itoa(a.cfg.pollIntervalMs),
	}
	isDeposited := false
	watchExit := a.runCLI(ctx, flow, cliCall{binary: "crypto-cli", args: watchArgs}, func(event map[string]any) {
		flow.relay("crypto", event)
		if event["event"] == "deposit_confirmed" {
			isDeposited = true
		}
	})
	if isDeposited {
		return true
	}
	if depositTx, isSeen := flow.receipt["tx_hash"]; isSeen {
		flow.log.Error("USDT deposit was seen but not confirmed; no payout made, needs manual follow-up",
			"exit_code", watchExit, "deposit_tx_hash", depositTx, "expected_units", expectedUnits)
	}
	flow.stop(stopReason(watchExit, "deposit_timeout", "deposit_error"))
	return false
}

// sendUSDT runs one send at a time; see usdtSendMu.
func (a *app) sendUSDT(ctx context.Context, flow flowContext, req buyRequest) int {
	a.usdtSendMu.Lock()
	defer a.usdtSendMu.Unlock()
	// A fresh deadline, started once the lock is held: the customer has already paid, so
	// time spent waiting for the PIX or for other sends must not cut this send short.
	ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), seconds(a.cfg.maxFlowSecs))
	defer cancel()
	sendArgs := []string{
		"send-usdt", "--amount-brl-cents", itoa(req.AmountCents), "--to-address", req.ToAddress,
		"--confirmations", itoa(a.cfg.confirmations),
		"--broadcast-timeout-secs", itoa(a.cfg.broadcastTimeoutSecs), "--poll-interval-ms", itoa(a.cfg.pollIntervalMs),
	}
	return a.runCLI(ctx, flow, cliCall{binary: "crypto-cli", args: sendArgs}, func(event map[string]any) {
		flow.relay("crypto", event)
	})
}

func (a *app) startFlow(w http.ResponseWriter, flowName string) (flowContext, bool) {
	requestID, err := newRequestID()
	if err != nil {
		slog.Error("failed to generate request id", "flow", flowName, "error", err)
		http.Error(w, "internal error", http.StatusInternalServerError)
		return flowContext{}, false
	}
	log := slog.With("request_id", requestID, "flow", flowName)
	stream, err := openEventStream(w, log)
	if err != nil {
		log.Error("failed to open event stream", "error", err)
		http.Error(w, "streaming unsupported", http.StatusInternalServerError)
		return flowContext{}, false
	}
	return flowContext{requestID: requestID, log: log, stream: stream, receipt: map[string]any{}}, true
}

// takeFlowSlot tells the browser to come back later when too many orders are open.
func (a *app) takeFlowSlot(flow flowContext) bool {
	select {
	case a.flowSlots <- struct{}{}:
		return true
	default:
		flow.reject("the server is busy, try again in a few minutes", errors.New("all flow slots are taken"))
		return false
	}
}

func (a *app) releaseFlowSlot() {
	<-a.flowSlots
}

// detachedContext outlives the request on purpose: once the customer pays or deposits,
// closing the tab must not stop the step that sends their money. It is still bounded by
// the maximum flow duration.
func (a *app) detachedContext(r *http.Request) (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.WithoutCancel(r.Context()), seconds(a.cfg.maxFlowSecs))
}

func (a *app) validateBuy(req buyRequest) error {
	if err := a.validateAmount(req.AmountCents); err != nil {
		return err
	}
	if !evmAddressPattern.MatchString(req.ToAddress) {
		return errors.New("to_address must be a Polygon address (0x + 40 hex characters)")
	}
	return nil
}

func (a *app) validateSell(req sellRequest) error {
	if err := a.validateAmount(req.AmountCents); err != nil {
		return err
	}
	if err := validatePixKey(req.PixKeyType, req.PixKey); err != nil {
		return err
	}
	if req.AmountCents-a.cfg.feeCents < a.cfg.minPayoutCents {
		return fmt.Errorf("amount minus the fee must be at least %d centavos", a.cfg.minPayoutCents)
	}
	return nil
}

func (a *app) validateAmount(amountCents int64) error {
	if amountCents <= 0 || amountCents > a.cfg.maxAmountCents {
		return fmt.Errorf("amount_cents must be between 1 and %d", a.cfg.maxAmountCents)
	}
	return nil
}

func stopReason(exitCode int, onTimeout, onError string) string {
	if exitCode == exitCodeExpired {
		return onTimeout
	}
	return onError
}

// relay forwards one CLI event to the browser. A failure reaches the browser only as a
// short message; the CLI has already logged the full error.
func (f flowContext) relay(stage string, event map[string]any) {
	if event["event"] == "error" {
		event = map[string]any{"event": "error", "message": failureMessages[stage]}
	}
	event["stage"] = stage
	f.capture(event)
	f.stream.send(event)
}

func (f flowContext) capture(event map[string]any) {
	for _, key := range receiptKeys {
		if value, ok := event[key]; ok {
			f.receipt[key] = value
		}
	}
}

func (f flowContext) reject(userMessage string, cause error) {
	f.log.Info("request rejected", "reason", cause)
	f.stream.send(map[string]any{"stage": "backend", "event": "error", "message": userMessage})
}

func (f flowContext) stop(reason string) {
	f.log.Warn("flow stopped", "reason", reason)
	f.stream.send(map[string]any{"stage": "backend", "event": "stopped", "reason": reason, "receipt": f.receipt})
}

func (f flowContext) finish(isSuccess bool) {
	f.log.Info("flow finished", "success", isSuccess)
	f.receipt["success"] = isSuccess
	f.stream.send(map[string]any{"stage": "backend", "event": "done", "success": isSuccess, "receipt": f.receipt})
}

// decodeBody accepts only application/json. Browsers cannot send that cross-origin
// without a CORS preflight, which this server never approves.
func decodeBody(w http.ResponseWriter, r *http.Request, target any) error {
	mediaType, _, err := mime.ParseMediaType(r.Header.Get("Content-Type"))
	if err != nil || mediaType != "application/json" {
		return errors.New("Content-Type must be application/json")
	}
	decoder := json.NewDecoder(http.MaxBytesReader(w, r.Body, maxRequestBodyBytes))
	decoder.DisallowUnknownFields()
	return decoder.Decode(target)
}

func newRequestID() (string, error) {
	random := make([]byte, requestIDBytes)
	if _, err := rand.Read(random); err != nil {
		return "", fmt.Errorf("read random bytes: %w", err)
	}
	return "ord_" + hex.EncodeToString(random), nil
}

func itoa(value int64) string {
	return strconv.FormatInt(value, 10)
}
