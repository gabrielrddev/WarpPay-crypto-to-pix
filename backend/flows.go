package main

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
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
	exitCodeExpired     = 3
	exitCodeNotFound    = 4

	stagePreparing = "preparing"
	stageCharge    = "charge"
	stageTransfer  = "transfer"
	stageDeposit   = "deposit"
	stagePayout    = "payout"
)

var (
	evmAddressPattern = regexp.MustCompile(`^0x[0-9a-fA-F]{40}$`)
	txHashPattern     = regexp.MustCompile(`^0x[0-9a-fA-F]{64}$`)
	zeroAddress       = "0x0000000000000000000000000000000000000000"
	receiptKeys       = []string{
		"exchange_rate", "rate_source", "amount_usdt", "amount_usdt_base_units",
		"tx_hash", "confirmations", "block_number", "confirmed_at", "transaction_id",
		"receive_address", "expected_usdt", "received_usdt_base_units", "payout_id",
		"payout_provider_fee_cents", "payout_net_cents", "simulated",
	}
	failureMessages = map[string]string{
		"pix":    "The PIX provider could not complete this step.",
		"crypto": "The blockchain step could not be completed.",
	}
)

type app struct {
	cfg       config
	orders    *orderStore
	deposits  depositReservations
	flowSlots chan struct{}
	// A single sender prevents two orders from selecting the same wallet nonce.
	usdtSendMu sync.Mutex
}

func newApp(cfg config, orders *orderStore) *app {
	return &app{
		cfg:       cfg,
		orders:    orders,
		deposits:  depositReservations{dir: orders.dir, tagMax: cfg.depositTagMax},
		flowSlots: make(chan struct{}, cfg.maxOpenFlows),
	}
}

type flowContext struct {
	requestID       string
	log             *slog.Logger
	order           *order
	store           *orderStore
	key             string
	token           string
	publish         func(map[string]any)
	hasStorageError bool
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
		"polygon_chain_id": a.cfg.polygonChainID,
		"pix_sandbox":      a.cfg.pixSandbox,
	})
	if err != nil {
		slog.Error("failed to write config response", "error", err)
	}
}

func (a *app) handleBuy(w http.ResponseWriter, r *http.Request) {
	var request buyRequest
	if err := decodeBody(w, r, &request); err != nil {
		a.rejectRequest(w, "invalid request body", err)
		return
	}
	if err := a.validateBuy(request); err != nil {
		a.rejectRequest(w, err.Error(), err)
		return
	}

	pixTotal := request.AmountCents + a.cfg.feeCents
	entry := order{Flow: "buy", ToAddress: request.ToAddress, Receipt: map[string]any{
		"flow": "buy", "fee_cents": a.cfg.feeCents, "net_brl_cents": request.AmountCents,
		"pix_total_cents": pixTotal,
	}}
	flow, release, accepted := a.acceptOrder(w, r, &entry)
	if !accepted {
		return
	}
	defer release()
	ctx, cancel := a.detachedContext(r)
	defer cancel()

	quoteArgs := []string{"quote-usdt", "--amount-brl-cents", strconv.FormatInt(request.AmountCents, 10), "--check-funding-to", request.ToAddress}
	if !a.quote(ctx, flow, quoteArgs) || !flow.checkpoint(stageCharge) {
		return
	}
	a.chargeBuy(ctx, flow, pixTotal)
}

func (a *app) chargeBuy(ctx context.Context, flow *flowContext, pixTotal int64) {
	args := []string{
		"create-and-watch", "--amount-cents", strconv.FormatInt(pixTotal, 10), "--external-id", flow.requestID,
		"--expires-in-secs", strconv.FormatInt(a.cfg.pixExpiresSecs, 10), "--poll-interval-ms", strconv.FormatInt(a.cfg.pollIntervalMs, 10),
	}
	if a.cfg.pixSandbox {
		args = append(args, "--sandbox")
	}
	isPaid := false
	exit := a.runCLI(ctx, flow, cliCall{binary: "pix-cli", args: args}, func(event map[string]any) {
		if event["event"] == "payment_confirmed" && readEventInteger(event, "amount_cents") == strconv.FormatInt(pixTotal, 10) {
			isPaid = true
			flow.order.Receipt["pix_paid"] = true
		} else if event["event"] == "payment_confirmed" {
			flow.log.Error("confirmed charge amount did not match", "transaction_id", event["transaction_id"])
			return
		}
		flow.relay("pix", event)
	})
	switch {
	case isPaid:
		a.sendUSDT(ctx, flow)
	case exit == exitCodeExpired:
		flow.stop(orderStopped, "expired")
	default:
		flow.stop(orderNeedsReview, "needs_review")
	}
}

func (a *app) handleSell(w http.ResponseWriter, r *http.Request) {
	var request sellRequest
	if err := decodeBody(w, r, &request); err != nil {
		a.rejectRequest(w, "invalid request body", err)
		return
	}
	if err := a.validateSell(request); err != nil {
		a.rejectRequest(w, err.Error(), err)
		return
	}
	if _, valid := readOrderKey(r); !valid {
		http.Error(w, "invalid order token", http.StatusBadRequest)
		return
	}

	payout := request.AmountCents - a.cfg.feeCents
	entry := order{Flow: "sell", PixKeyType: request.PixKeyType, Receipt: map[string]any{
		"flow": "sell", "fee_cents": a.cfg.feeCents, "gross_brl_cents": request.AmountCents,
		"payout_cents": payout, "simulated": a.cfg.pixSandbox,
	}}
	if !a.cfg.pixSandbox {
		sealed, err := sealOrderValue(r.Header.Get(orderHeader), pixKeyPurpose, request.PixKey)
		if err != nil {
			slog.Error("failed to protect PIX destination", "error", err)
			http.Error(w, "order unavailable", http.StatusInternalServerError)
			return
		}
		entry.SealedPixKey = sealed
	}

	flow, release, accepted := a.acceptOrder(w, r, &entry)
	if !accepted {
		return
	}
	defer release()
	ctx, cancel := a.detachedContext(r)
	defer cancel()

	if !a.quote(ctx, flow, []string{"quote-usdt", "--amount-brl-cents", strconv.FormatInt(request.AmountCents, 10)}) {
		return
	}
	units, err := a.deposits.reserve(entry.QuotedUnits, entry.ID)
	if err != nil {
		flow.log.Warn("could not reserve deposit amount", "error", err, "quoted_units", entry.QuotedUnits)
		flow.stop(orderStopped, "deposit_unavailable")
		return
	}
	entry.DepositUnits = units
	if !flow.checkpoint(stageDeposit) || !a.waitForDeposit(ctx, flow) {
		return
	}
	a.sendPayout(ctx, flow, request.PixKey, payout)
}

func (a *app) quote(ctx context.Context, flow *flowContext, args []string) bool {
	var units string
	exit := a.runCLI(ctx, flow, cliCall{binary: "crypto-cli", args: args}, func(event map[string]any) {
		if event["event"] == "usdt_quoted" {
			units, _ = event["quoted_usdt_base_units"].(string)
		}
		flow.relay("crypto", event)
	})
	quoted, err := strconv.ParseUint(units, 10, 64)
	if exit != 0 || err != nil || quoted == 0 {
		flow.log.Error("could not quote USDT", "exit_code", exit, "error", err)
		flow.stop(orderStopped, "quote_error")
		return false
	}
	flow.order.QuotedUnits = quoted
	return !flow.hasStorageError
}

func (a *app) waitForDeposit(ctx context.Context, flow *flowContext) bool {
	entry := flow.order
	scanSeconds := a.cfg.depositTimeoutSecs
	if entry.DepositFromBlock > 0 {
		scanSeconds += a.cfg.confirmationTimeoutSecs
	}
	args := []string{
		"watch-usdt", "--expected-base-units", strconv.FormatUint(entry.DepositUnits, 10),
		"--confirmations", strconv.FormatInt(a.cfg.confirmations, 10), "--deposit-timeout-secs", strconv.FormatInt(scanSeconds, 10),
		"--confirmation-timeout-secs", strconv.FormatInt(a.cfg.confirmationTimeoutSecs, 10), "--poll-interval-ms", strconv.FormatInt(a.cfg.pollIntervalMs, 10),
	}
	if entry.DepositFromBlock > 0 {
		args = append(args, "--from-block", strconv.FormatUint(entry.DepositFromBlock, 10),
			"--deposit-expires-at-ms", strconv.FormatInt(entry.DepositExpiresAt, 10))
	}
	isDeposited := false
	exit := a.runCLI(ctx, flow, cliCall{binary: "crypto-cli", args: args}, func(event map[string]any) {
		switch event["event"] {
		case "awaiting_deposit":
			block, blockErr := strconv.ParseUint(readEventInteger(event, "from_block"), 10, 64)
			expiresAt, timeErr := strconv.ParseInt(readEventInteger(event, "deposit_expires_at"), 10, 64)
			if blockErr != nil || timeErr != nil || block == 0 || expiresAt <= 0 {
				flow.log.Error("invalid deposit window", "error", errors.Join(blockErr, timeErr))
				return
			}
			entry.DepositFromBlock, entry.DepositExpiresAt = block, expiresAt
		case "deposit_confirmed":
			if readEventInteger(event, "received_usdt_base_units") != strconv.FormatUint(entry.DepositUnits, 10) {
				flow.log.Error("confirmed deposit amount did not match", "tx_hash", event["tx_hash"])
				return
			}
			isDeposited = true
			entry.Receipt["deposit_confirmed"] = true
		}
		flow.relay("crypto", event)
	})
	if isDeposited {
		return !flow.hasStorageError
	}
	if _, seen := entry.Receipt["tx_hash"]; seen || exit != exitCodeExpired {
		flow.stop(orderNeedsReview, "needs_review")
	} else {
		flow.stop(orderStopped, "deposit_timeout")
	}
	return false
}

func (a *app) sendUSDT(ctx context.Context, flow *flowContext) {
	a.usdtSendMu.Lock()
	defer a.usdtSendMu.Unlock()
	if !flow.checkpoint(stageTransfer) {
		return
	}
	// The customer already paid. Time in the wallet queue should not consume the send window.
	ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), seconds(a.cfg.maxFlowSecs))
	defer cancel()
	args := []string{
		"send-usdt", "--expected-base-units", strconv.FormatUint(flow.order.QuotedUnits, 10),
		"--to-address", flow.order.ToAddress, "--confirmations", strconv.FormatInt(a.cfg.confirmations, 10),
		"--broadcast-timeout-secs", strconv.FormatInt(a.cfg.broadcastTimeoutSecs, 10), "--poll-interval-ms", strconv.FormatInt(a.cfg.pollIntervalMs, 10),
	}
	a.finishAfterCLI(ctx, flow, cliCall{binary: "crypto-cli", args: args}, "crypto", "tx_confirmed")
}

func (a *app) sendPayout(ctx context.Context, flow *flowContext, pixKey string, amount int64) {
	if !flow.checkpoint(stagePayout) {
		return
	}
	if a.cfg.pixSandbox {
		flow.relay("pix", map[string]any{"event": "payout_completed", "simulated": true, "payout_net_cents": amount})
		flow.finish()
		return
	}
	call := cliCall{
		binary: "pix-cli",
		args: []string{
			"payout", "--amount-cents", strconv.FormatInt(amount, 10), "--pix-key-type", flow.order.PixKeyType,
			"--external-id", flow.requestID, "--timeout-secs", strconv.FormatInt(a.cfg.payoutTimeoutSecs, 10),
			"--poll-interval-ms", strconv.FormatInt(a.cfg.pollIntervalMs, 10),
		},
		extraEnv: []string{"PAYOUT_PIX_KEY=" + pixKey},
	}
	a.finishAfterCLI(ctx, flow, call, "pix", "payout_completed")
}

func (a *app) finishAfterCLI(ctx context.Context, flow *flowContext, call cliCall, stage, terminalEvent string) {
	confirmed := false
	a.runCLI(ctx, flow, call, func(event map[string]any) {
		if event["event"] == "tx_prepared" && !flow.savePreparedTransfer(event) {
			return
		}
		if event["event"] == terminalEvent {
			if terminalEvent == "tx_confirmed" {
				hash, _ := flow.order.Receipt["tx_hash"].(string)
				if !txHashPattern.MatchString(hash) || event["tx_hash"] != hash {
					flow.log.Error("confirmed transfer did not match the prepared hash")
					return
				}
			}
			if terminalEvent == "payout_completed" && readEventInteger(event, "amount_cents") != readEventInteger(flow.order.Receipt, "payout_cents") {
				flow.log.Error("confirmed PIX amount did not match", "payout_id", event["payout_id"])
				return
			}
			confirmed = true
		}
		flow.relay(stage, event)
	})
	if confirmed {
		flow.finish()
	} else {
		flow.stop(orderNeedsReview, "needs_review")
	}
}

func (f *flowContext) savePreparedTransfer(event map[string]any) bool {
	encoded, _ := event["signed_transfer"].(string)
	if encoded == "" {
		f.log.Error("prepared transaction did not include a signed transfer")
		f.hasStorageError = true
		return false
	}
	sealed, err := sealOrderValue(f.token, transferPurpose, encoded)
	if err != nil {
		f.log.Error("failed to protect signed transfer", "error", err)
		f.hasStorageError = true
		return false
	}
	f.order.SealedTransfer = sealed
	return true
}

func (a *app) acceptOrder(w http.ResponseWriter, r *http.Request, entry *order) (*flowContext, func(), bool) {
	key, valid := readOrderKey(r)
	if !valid {
		http.Error(w, "invalid order token", http.StatusBadRequest)
		return &flowContext{}, func() {}, false
	}
	if !a.takeFlowSlot() {
		a.rejectRequest(w, "the server is busy, try again in a few minutes", errors.New("all flow slots are taken"))
		return &flowContext{}, func() {}, false
	}
	stream, err := openEventStream(w, a.cfg.streamWriteTimeout())
	if err != nil {
		a.releaseFlowSlot()
		http.Error(w, "streaming unavailable", http.StatusInternalServerError)
		return &flowContext{}, func() {}, false
	}
	id, err := newRequestID()
	if err != nil {
		a.releaseFlowSlot()
		slog.Error("failed to generate order id", "error", err)
		http.Error(w, "order unavailable", http.StatusInternalServerError)
		return &flowContext{}, func() {}, false
	}
	entry.ID = id
	entry.State = orderRunning
	entry.Stage = stagePreparing
	entry.Network = a.cfg.polygonChainID
	entry.Profile = a.cfg.profile
	entry.CreatedAt = nowMillis()
	entry.Events = []map[string]any{{"stage": "backend", "event": "order_started", "order_id": id, "elapsed_ms": 0}}
	if err := a.orders.begin(key, entry); err != nil {
		a.releaseFlowSlot()
		if errors.Is(err, errOrderExists) {
			http.Error(w, "order already exists", http.StatusConflict)
		} else {
			slog.Error("failed to create order", "request_id", id, "error", err)
			http.Error(w, "order unavailable", http.StatusInternalServerError)
		}
		return &flowContext{}, func() {}, false
	}

	flow := a.orderFlow(key, r.Header.Get(orderHeader), entry)
	stream.open(flow.log)
	flow.publish = stream.send
	flow.publish(entry.Events[0])
	return flow, func() {
		a.orders.release(key)
		a.releaseFlowSlot()
	}, true
}

func (a *app) orderFlow(key, token string, entry *order) *flowContext {
	return &flowContext{
		requestID: entry.ID, order: entry, store: a.orders, key: key, token: token,
		log:     slog.With("request_id", entry.ID, "flow", entry.Flow),
		publish: func(map[string]any) {},
	}
}

func (a *app) rejectRequest(w http.ResponseWriter, message string, cause error) {
	log := slog.Default()
	log.Info("request rejected", "reason", cause)
	stream, err := openEventStream(w, a.cfg.streamWriteTimeout())
	if err != nil {
		http.Error(w, message, http.StatusBadRequest)
		return
	}
	stream.open(log)
	stream.send(map[string]any{"stage": "backend", "event": "error", "message": message})
}

func (a *app) takeFlowSlot() bool {
	select {
	case a.flowSlots <- struct{}{}:
		return true
	default:
		return false
	}
}

func (a *app) releaseFlowSlot() {
	<-a.flowSlots
}

func (a *app) detachedContext(r *http.Request) (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.WithoutCancel(r.Context()), seconds(a.cfg.maxFlowSecs))
}

func (a *app) validateBuy(request buyRequest) error {
	if err := a.validateAmount(request.AmountCents); err != nil {
		return err
	}
	if !evmAddressPattern.MatchString(request.ToAddress) || request.ToAddress == zeroAddress {
		return errors.New("to_address must be a nonzero Polygon address (0x + 40 hex characters)")
	}
	return nil
}

func (a *app) validateSell(request sellRequest) error {
	if err := a.validateAmount(request.AmountCents); err != nil {
		return err
	}
	if err := validatePixKey(request.PixKeyType, request.PixKey); err != nil {
		return err
	}
	if request.AmountCents-a.cfg.feeCents < a.cfg.minPayoutCents {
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

func (f *flowContext) checkpoint(stage string) bool {
	f.order.Stage = stage
	return f.save()
}

func (f *flowContext) save() bool {
	if f.hasStorageError {
		return false
	}
	if err := f.store.save(f.key, f.order); err != nil {
		f.log.Error("failed to save order", "stage", f.order.Stage, "error", err)
		f.hasStorageError = true
		f.publish(map[string]any{"stage": "backend", "event": "error", "message": "The order could not be updated. Check its status before retrying."})
		return false
	}
	return true
}

func (f *flowContext) relay(stage string, event map[string]any) {
	delete(event, "signed_transfer")
	if event["event"] == "error" {
		event = map[string]any{"event": "error", "message": failureMessages[stage]}
	}
	event["stage"] = stage
	for _, key := range receiptKeys {
		if value, exists := event[key]; exists {
			f.order.Receipt[key] = value
		}
	}
	f.emit(event)
}

func (f *flowContext) emit(event map[string]any) {
	event["elapsed_ms"] = max(0, nowMillis()-f.order.CreatedAt)
	f.order.Events = append(f.order.Events, event)
	if f.save() {
		f.publish(event)
	}
}

func (f *flowContext) stop(state, reason string) {
	f.log.Warn("order stopped", "reason", reason, "stage", f.order.Stage, "receipt", f.order.Receipt)
	f.order.State = state
	f.order.Receipt["success"] = false
	if state == orderStopped {
		f.order.SealedPixKey = ""
	}
	f.emit(map[string]any{"stage": "backend", "event": "stopped", "reason": reason, "success": false, "receipt": f.order.Receipt})
}

func (f *flowContext) finish() {
	f.order.State = orderCompleted
	f.order.SealedPixKey = ""
	f.order.SealedTransfer = ""
	f.order.Receipt["success"] = true
	f.emit(map[string]any{"stage": "backend", "event": "done", "success": true, "receipt": f.order.Receipt})
}

func decodeBody(w http.ResponseWriter, r *http.Request, target any) error {
	mediaType, _, err := mime.ParseMediaType(r.Header.Get("Content-Type"))
	if err != nil || mediaType != "application/json" {
		return errors.New("Content-Type must be application/json")
	}
	decoder := json.NewDecoder(http.MaxBytesReader(w, r.Body, maxRequestBodyBytes))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(target); err != nil {
		return err
	}
	var extra json.RawMessage
	if err := decoder.Decode(&extra); !errors.Is(err, io.EOF) {
		return errors.New("expected exactly one JSON object")
	}
	return nil
}

func newRequestID() (string, error) {
	random := make([]byte, requestIDBytes)
	if _, err := rand.Read(random); err != nil {
		return "", fmt.Errorf("read random bytes: %w", err)
	}
	return "ord_" + hex.EncodeToString(random), nil
}

func readEventInteger(event map[string]any, key string) string {
	value, _ := event[key].(json.Number)
	if value != "" {
		return value.String()
	}
	if integer, ok := event[key].(int64); ok {
		return strconv.FormatInt(integer, 10)
	}
	text, _ := event[key].(string)
	return text
}
