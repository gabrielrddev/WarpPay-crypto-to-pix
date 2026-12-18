package main

import (
	"context"
	"crypto/aes"
	"crypto/cipher"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"errors"
	"log/slog"
	"net/http"
	"strconv"
)

const (
	pixKeyPurpose   = "pix destination"
	transferPurpose = "signed polygon transfer"
)

func (a *app) handleReconcile(w http.ResponseWriter, r *http.Request) {
	key, valid := readOrderKey(r)
	if !valid {
		http.Error(w, "invalid order token", http.StatusBadRequest)
		return
	}
	if !a.takeFlowSlot() {
		http.Error(w, "server is busy", http.StatusServiceUnavailable)
		return
	}
	if !a.orders.claimRecovery(key) {
		a.releaseFlowSlot()
		w.WriteHeader(http.StatusAccepted)
		return
	}
	entry, _, err := a.orders.load(key)
	if err != nil {
		a.orders.release(key)
		a.releaseFlowSlot()
		writeOrderError(w, err)
		return
	}
	if entry.State == orderCompleted || entry.State == orderStopped {
		a.orders.release(key)
		a.releaseFlowSlot()
		writeOrder(w, entry)
		return
	}
	if entry.Network != a.cfg.polygonChainID || entry.Profile != a.cfg.profile {
		a.orders.release(key)
		a.releaseFlowSlot()
		slog.Warn("order recovery refused after settlement configuration changed", "request_id", entry.ID, "chain_id", entry.Network)
		http.Error(w, "order belongs to a different settlement configuration", http.StatusConflict)
		return
	}

	flow := a.orderFlow(key, r.Header.Get(orderHeader), &entry)
	if len(entry.Events) > 0 && entry.Events[len(entry.Events)-1]["event"] == "stopped" {
		entry.Events = entry.Events[:len(entry.Events)-1]
	}
	entry.State = orderRunning
	if !flow.save() {
		a.orders.release(key)
		a.releaseFlowSlot()
		http.Error(w, "order unavailable", http.StatusInternalServerError)
		return
	}
	ctx, cancel := a.detachedContext(r)
	go func() {
		defer a.orders.release(key)
		defer a.releaseFlowSlot()
		defer cancel()
		a.reconcile(ctx, flow)
	}()
	w.WriteHeader(http.StatusAccepted)
}

func (a *app) reconcile(ctx context.Context, flow *flowContext) {
	entry := flow.order
	switch entry.Stage {
	case stagePreparing:
		flow.stop(orderStopped, "interrupted")
	case stageCharge:
		a.reconcileCharge(ctx, flow)
	case stageTransfer:
		a.reconcileTransfer(ctx, flow)
	case stageDeposit:
		a.reconcileDeposit(ctx, flow)
	case stagePayout:
		a.reconcilePayout(ctx, flow)
	default:
		flow.log.Error("unknown recovery stage", "stage", entry.Stage)
		flow.stop(orderNeedsReview, "needs_review")
	}
}

func (a *app) reconcileTransfer(ctx context.Context, flow *flowContext) {
	entry := flow.order
	hash, _ := entry.Receipt["tx_hash"].(string)
	if hash == "" {
		// The CLI cannot broadcast without first saving its signed transaction.
		a.sendUSDT(ctx, flow)
		return
	}
	args := []string{"check-transfer", "--tx-hash", hash, "--to-address", entry.ToAddress,
		"--expected-base-units", strconv.FormatUint(entry.QuotedUnits, 10), "--confirmations", strconv.FormatInt(a.cfg.confirmations, 10)}
	var status string
	call := cliCall{binary: "crypto-cli", args: args}
	exit := a.runCLI(ctx, flow, call, func(event map[string]any) {
		if event["tx_hash"] == hash {
			status, _ = event["event"].(string)
			flow.relay("crypto", event)
		}
	})
	if status == "tx_confirmed" && exit == 0 {
		flow.finish()
		return
	}
	if status != "tx_unknown" || exit != exitCodeExpired {
		flow.stop(orderNeedsReview, "needs_review")
		return
	}
	encoded, err := openOrderValue(flow.token, transferPurpose, entry.SealedTransfer)
	if err != nil {
		flow.log.Error("failed to open original signed transfer", "error", err)
		flow.stop(orderNeedsReview, "needs_review")
		return
	}
	a.usdtSendMu.Lock()
	defer a.usdtSendMu.Unlock()
	args[0] = "publish-transfer"
	args = append(args, "--broadcast-timeout-secs", strconv.FormatInt(a.cfg.broadcastTimeoutSecs, 10),
		"--poll-interval-ms", strconv.FormatInt(a.cfg.pollIntervalMs, 10))
	a.finishAfterCLI(ctx, flow, cliCall{binary: "crypto-cli", args: args, input: encoded}, "crypto", "tx_confirmed")
}

func (a *app) reconcileCharge(ctx context.Context, flow *flowContext) {
	receipt := flow.order.Receipt
	if paid, _ := receipt["pix_paid"].(bool); paid {
		a.sendUSDT(ctx, flow)
		return
	}
	var status string
	knownCharge, _ := receipt["transaction_id"].(string)
	call := cliCall{binary: "pix-cli", args: []string{"check-status", "--external-id", flow.requestID}}
	exit := a.runCLI(ctx, flow, call, func(event map[string]any) {
		if event["event"] == "status" && event["external_id"] == flow.requestID &&
			(knownCharge == "" || event["transaction_id"] == knownCharge) &&
			readEventInteger(event, "amount_cents") == readEventInteger(receipt, "pix_total_cents") {
			status, _ = event["status"].(string)
			if status == "PAID" {
				receipt["pix_paid"] = true
				event["event"] = "payment_confirmed"
				flow.relay("pix", event)
			}
		}
	})
	switch {
	case exit == 0 && status == "PAID":
		a.sendUSDT(ctx, flow)
	case exit == 0 && status == "EXPIRED":
		flow.stop(orderStopped, "expired")
	default:
		flow.stop(orderNeedsReview, "needs_review")
	}
}

func (a *app) reconcilePayout(ctx context.Context, flow *flowContext) {
	entry := flow.order
	amount, valid := readPayoutCents(entry)
	if !valid {
		flow.stop(orderNeedsReview, "needs_review")
		return
	}
	if a.cfg.pixSandbox {
		a.sendPayout(ctx, flow, "", amount)
		return
	}
	var status string
	args := []string{"check-payout", "--external-id", entry.ID}
	exit := a.runCLI(ctx, flow, cliCall{binary: "pix-cli", args: args}, func(event map[string]any) {
		status, _ = event["event"].(string)
		if status == "payout_completed" && readEventInteger(event, "amount_cents") == strconv.FormatInt(amount, 10) {
			flow.relay("pix", event)
		} else if status == "payout_completed" {
			flow.log.Error("reconciled PIX amount did not match", "payout_id", event["payout_id"])
			status = ""
		}
	})
	if exit == exitCodeNotFound && status == "payout_not_found" {
		// The same external ID and amount are idempotent even if the first request was in flight.
		pixKey, err := openOrderValue(flow.token, pixKeyPurpose, entry.SealedPixKey)
		if err != nil {
			flow.log.Error("failed to open PIX destination for recovery", "error", err)
			flow.stop(orderNeedsReview, "needs_review")
			return
		}
		a.sendPayout(ctx, flow, pixKey, amount)
	} else if status == "payout_completed" {
		flow.finish()
	} else {
		flow.stop(orderNeedsReview, "needs_review")
	}
}

func (a *app) reconcileDeposit(ctx context.Context, flow *flowContext) {
	entry := flow.order
	amount, valid := readPayoutCents(entry)
	if !valid {
		flow.stop(orderNeedsReview, "needs_review")
		return
	}
	var pixKey string
	if !a.cfg.pixSandbox {
		key, err := openOrderValue(flow.token, pixKeyPurpose, entry.SealedPixKey)
		if err != nil {
			flow.log.Error("failed to open PIX destination", "error", err)
			flow.stop(orderNeedsReview, "needs_review")
			return
		}
		pixKey = key
	}
	deposited, _ := entry.Receipt["deposit_confirmed"].(bool)
	switch {
	case deposited:
		a.sendPayout(ctx, flow, pixKey, amount)
	case entry.DepositFromBlock == 0 || entry.DepositExpiresAt <= 0:
		// No deposit instructions could have been delivered without a persisted start block.
		flow.stop(orderStopped, "interrupted")
	case a.waitForDeposit(ctx, flow):
		a.sendPayout(ctx, flow, pixKey, amount)
	}
}

func readPayoutCents(entry *order) (int64, bool) {
	amount, err := strconv.ParseInt(readEventInteger(entry.Receipt, "payout_cents"), 10, 64)
	return amount, err == nil && amount > 0
}

func orderCipher(token, purpose string) (cipher.AEAD, error) {
	secret := sha256.Sum256([]byte("WarpPay v1 " + purpose + ":" + token))
	block, err := aes.NewCipher(secret[:])
	if err != nil {
		return nil, err
	}
	return cipher.NewGCM(block)
}

func sealOrderValue(token, purpose, value string) (string, error) {
	aead, err := orderCipher(token, purpose)
	if err != nil {
		return "", err
	}
	nonce := make([]byte, aead.NonceSize())
	if _, err := rand.Read(nonce); err != nil {
		return "", err
	}
	return base64.RawStdEncoding.EncodeToString(aead.Seal(nonce, nonce, []byte(value), nil)), nil
}

func openOrderValue(token, purpose, sealed string) (string, error) {
	data, err := base64.RawStdEncoding.DecodeString(sealed)
	if err != nil {
		return "", err
	}
	aead, err := orderCipher(token, purpose)
	if err != nil {
		return "", err
	}
	if len(data) < aead.NonceSize() {
		return "", errors.New("encrypted order value is truncated")
	}
	key, err := aead.Open(nil, data[:aead.NonceSize()], data[aead.NonceSize():], nil)
	return string(key), err
}
