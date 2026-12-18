package main

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
)

const validAddress = "0x000000000000000000000000000000000000dEaD"
const testTxHash = "0x1111111111111111111111111111111111111111111111111111111111111111"

var testTokens atomic.Uint64

func nextToken() string {
	return fmt.Sprintf("00000000-0000-4000-8000-%012x", testTokens.Add(1))
}

func testConfig(binDir string) config {
	return config{
		binDir:                  binDir,
		feeCents:                100,
		minPayoutCents:          350,
		maxAmountCents:          1_000_000,
		confirmations:           5,
		depositTagMax:           2,
		maxOpenFlows:            4,
		depositTimeoutSecs:      60,
		confirmationTimeoutSecs: 60,
		maxFlowSecs:             300,
		pollIntervalMs:          10,
		streamWriteTimeoutMs:    1000,
	}
}

func newTestApp(t *testing.T, cfg config) *app {
	t.Helper()
	if cfg.stateDir == "" {
		cfg.stateDir = filepath.Join(t.TempDir(), "orders")
	}
	store, lock, err := openOrderStore(cfg.stateDir)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := lock.Close(); err != nil {
			t.Error(err)
		}
	})
	return newApp(cfg, store)
}

// writeFakeCLI puts a shell script named like a real CLI into binDir, so tests never
// reach a real provider.
func writeFakeCLI(t *testing.T, binDir, name, script string) {
	t.Helper()
	path := filepath.Join(binDir, name)
	if err := os.WriteFile(path, []byte("#!/bin/sh\n"+script), 0o755); err != nil {
		t.Fatal(err)
	}
}

func postJSON(t *testing.T, a *app, ctx context.Context, path, body string) string {
	t.Helper()
	return sendJSON(a, ctx, path, body, nextToken()).Body.String()
}

func sendJSON(a *app, ctx context.Context, path, body, token string) *httptest.ResponseRecorder {
	request := httptest.NewRequest(http.MethodPost, path, strings.NewReader(body)).WithContext(ctx)
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set(orderHeader, token)
	recorder := httptest.NewRecorder()
	switch path {
	case "/api/buy":
		a.handleBuy(recorder, request)
	case "/api/sell":
		a.handleSell(recorder, request)
	}
	return recorder
}

// fakeSellCrypto answers quote-usdt with a fixed quote and confirms any watch-usdt,
// recording the watch arguments in watchArgsFile.
func fakeSellCrypto(watchArgsFile string) string {
	return `
case "$1" in
  quote-usdt) echo '{"event":"usdt_quoted","quoted_usdt_base_units":"1000000","exchange_rate":"5.00"}' ;;
  watch-usdt) echo "$@" >> ` + watchArgsFile + `; printf '{"event":"deposit_confirmed","tx_hash":"0xabc","received_usdt_base_units":"%s"}\n' "$3" ;;
esac
`
}

func TestBuyHidesProviderErrorsAndKeepsLargeNumbersExact(t *testing.T) {
	binDir := t.TempDir()
	writeFakeCLI(t, binDir, "pix-cli", `
echo '{"event":"qrcode_created","transaction_id":"pix_1"}'
echo '{"event":"payment_confirmed","transaction_id":"pix_1","amount_cents":10100}'
`)
	writeFakeCLI(t, binDir, "crypto-cli", `
if [ "$1" = "quote-usdt" ]; then
    echo '{"event":"usdt_quoted","quoted_usdt_base_units":"15000000"}'
    exit 0
fi
echo '{"event":"conversion_calculated","amount_usdt_base_units":123456789012345678901234}'
echo 'not json'
echo '{"event":"error","message":"HTTP 500: internal provider detail"}'
exit 1
`)

	body := postJSON(t, newTestApp(t, testConfig(binDir)), context.Background(), "/api/buy",
		`{"amount_cents": 10000, "to_address": "`+validAddress+`"}`)

	if strings.Contains(body, "internal provider detail") {
		t.Errorf("provider error reached the browser:\n%s", body)
	}
	if !strings.Contains(body, `"amount_usdt_base_units":123456789012345678901234`) {
		t.Errorf("large number was not kept exact:\n%s", body)
	}
	if !strings.Contains(body, `"pix_total_cents":10100`) || !strings.Contains(body, `"success":false`) {
		t.Errorf("unexpected stream:\n%s", body)
	}
}

func TestBuyKeepsRunningAfterTheBrowserDisconnects(t *testing.T) {
	binDir := t.TempDir()
	marker := filepath.Join(binDir, "usdt-sent")
	writeFakeCLI(t, binDir, "pix-cli", `sleep 0.2; echo '{"event":"payment_confirmed","amount_cents":10100}'`)
	writeFakeCLI(t, binDir, "crypto-cli", `
case "$1" in
    quote-usdt) echo '{"event":"usdt_quoted","quoted_usdt_base_units":"15000000"}' ;;
    send-usdt)
        echo '{"event":"tx_prepared","signed_transfer":"a7fe5673af","tx_hash":"`+testTxHash+`"}'
        IFS= read -r ack && [ "$ack" = 'broadcast `+testTxHash+`' ] || exit 1
        touch `+marker+`
        echo '{"event":"tx_confirmed","tx_hash":"`+testTxHash+`"}' ;;
esac`)

	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	postJSON(t, newTestApp(t, testConfig(binDir)), ctx, "/api/buy", `{"amount_cents": 10000, "to_address": "`+validAddress+`"}`)

	if _, err := os.Stat(marker); err != nil {
		t.Fatalf("USDT step did not run after the request was cancelled: %v", err)
	}
}

func TestSellWaitsForAReservedAmountAndPassesPixKeyThroughEnvironment(t *testing.T) {
	binDir := t.TempDir()
	payoutCall := filepath.Join(binDir, "payout-call")
	watchArgs := filepath.Join(binDir, "watch-args")
	writeFakeCLI(t, binDir, "crypto-cli", fakeSellCrypto(watchArgs))
	writeFakeCLI(t, binDir, "pix-cli", `echo "args=$@ key=$PAYOUT_PIX_KEY" > `+payoutCall+`; echo '{"event":"payout_completed","payout_id":"po_1","amount_cents":900}'`)

	body := postJSON(t, newTestApp(t, testConfig(binDir)), context.Background(), "/api/sell",
		`{"amount_cents": 1000, "pix_key": "ana@example.com", "pix_key_type": "EMAIL"}`)

	call, err := os.ReadFile(payoutCall)
	if err != nil {
		t.Fatal(err)
	}
	args, key, _ := strings.Cut(strings.TrimSpace(string(call)), " key=")
	if strings.Contains(args, "ana@example.com") || key != "ana@example.com" {
		t.Errorf("PIX key must come through the environment, got %q", call)
	}
	if !strings.Contains(args, "--amount-cents 900") {
		t.Errorf("payout must be amount minus fee, got %q", args)
	}
	watch, err := os.ReadFile(watchArgs)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(watch), "--expected-base-units 1000001") {
		t.Errorf("watch-usdt must wait for quote + tag, got %q", watch)
	}
	if !strings.Contains(body, `"success":true`) || !strings.Contains(body, `"exchange_rate":"5.00"`) {
		t.Errorf("unexpected stream:\n%s", body)
	}
}

func TestConcurrentSellsWithTheSameQuoteWaitForDifferentAmounts(t *testing.T) {
	binDir := t.TempDir()
	watchArgs := filepath.Join(binDir, "watch-args")
	writeFakeCLI(t, binDir, "crypto-cli", fakeSellCrypto(watchArgs))
	writeFakeCLI(t, binDir, "pix-cli", `echo '{"event":"payout_completed","amount_cents":900}'`)
	a := newTestApp(t, testConfig(binDir))

	// Hold the first reservation open, as a still-running order would.
	first, err := a.deposits.reserve(1_000_000, "already-open")
	if err != nil {
		t.Fatal(err)
	}
	postJSON(t, a, context.Background(), "/api/sell", `{"amount_cents": 1000, "pix_key": "ana@example.com", "pix_key_type": "EMAIL"}`)

	watch, err := os.ReadFile(watchArgs)
	if err != nil {
		t.Fatal(err)
	}
	if first != 1_000_001 || !strings.Contains(string(watch), "--expected-base-units 1000002") {
		t.Errorf("second order must skip the reserved amount %d, got %q", first, watch)
	}
}

func TestRequestValidation(t *testing.T) {
	binDir := t.TempDir()
	writeFakeCLI(t, binDir, "pix-cli", `echo ran > `+filepath.Join(binDir, "ran"))
	writeFakeCLI(t, binDir, "crypto-cli", `echo ran > `+filepath.Join(binDir, "ran"))
	a := newTestApp(t, testConfig(binDir))

	cases := []struct{ name, path, body string }{
		{"zero amount", "/api/buy", `{"amount_cents": 0, "to_address": "` + validAddress + `"}`},
		{"negative amount", "/api/buy", `{"amount_cents": -5, "to_address": "` + validAddress + `"}`},
		{"above maximum", "/api/buy", `{"amount_cents": 1000001, "to_address": "` + validAddress + `"}`},
		{"decimal amount", "/api/buy", `{"amount_cents": 10.5, "to_address": "` + validAddress + `"}`},
		{"bad address", "/api/buy", `{"amount_cents": 100, "to_address": "0x123"}`},
		{"unknown field", "/api/buy", `{"amount_cents": 100, "to_address": "` + validAddress + `", "x": 1}`},
		{"null body", "/api/buy", `null`},
		{"two JSON objects", "/api/buy", `{"amount_cents": 100, "to_address": "` + validAddress + `"}{}`},
		{"payout below minimum", "/api/sell", `{"amount_cents": 449, "pix_key": "a@b.co", "pix_key_type": "EMAIL"}`},
		{"bad key type", "/api/sell", `{"amount_cents": 1000, "pix_key": "a@b.co", "pix_key_type": "IBAN"}`},
		{"key does not match type", "/api/sell", `{"amount_cents": 1000, "pix_key": "abc", "pix_key_type": "CPF"}`},
		{"control character in key", "/api/sell", "{\"amount_cents\": 1000, \"pix_key\": \"a\\u0000@b.co\", \"pix_key_type\": \"EMAIL\"}"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			body := postJSON(t, a, context.Background(), tc.path, tc.body)
			if !strings.Contains(body, `"event":"error"`) {
				t.Errorf("expected a validation error, got:\n%s", body)
			}
		})
	}
	if _, err := os.Stat(filepath.Join(binDir, "ran")); err == nil {
		t.Error("a CLI ran for an invalid request")
	}
}

func TestNonJSONContentTypeIsRejected(t *testing.T) {
	binDir := t.TempDir()
	a := newTestApp(t, testConfig(binDir))
	request := httptest.NewRequest(http.MethodPost, "/api/buy",
		strings.NewReader(`{"amount_cents": 100, "to_address": "`+validAddress+`"}`))
	request.Header.Set("Content-Type", "text/plain")
	recorder := httptest.NewRecorder()
	a.handleBuy(recorder, request)
	if !strings.Contains(recorder.Body.String(), "invalid request body") {
		t.Errorf("text/plain must be rejected (CSRF), got:\n%s", recorder.Body.String())
	}
}

func TestBusyServerRejectsNewFlows(t *testing.T) {
	a := newTestApp(t, testConfig(t.TempDir()))
	for range a.cfg.maxOpenFlows {
		a.flowSlots <- struct{}{}
	}
	body := postJSON(t, a, context.Background(), "/api/buy", `{"amount_cents": 100, "to_address": "`+validAddress+`"}`)
	if !strings.Contains(body, "server is busy") {
		t.Errorf("unexpected stream:\n%s", body)
	}
}

func TestDepositReservations(t *testing.T) {
	dir := t.TempDir()
	deposits := depositReservations{dir: dir, tagMax: 2}
	first, err := deposits.reserve(500, "first")
	if err != nil {
		t.Fatal(err)
	}
	second, err := deposits.reserve(500, "second")
	if err != nil {
		t.Fatal(err)
	}
	if first != 501 || second != 502 {
		t.Fatalf("got %d and %d, want 501 and 502", first, second)
	}
	// A different quote whose range overlaps must skip amounts already reserved.
	if overlapping, err := deposits.reserve(499, "overlapping"); err != nil || overlapping != 500 {
		t.Fatalf("got %d, %v; want 500", overlapping, err)
	}
	resumed := depositReservations{dir: dir, tagMax: 2}
	if _, err := resumed.reserve(500, "after-restart"); !errors.Is(err, errNoFreeDepositAmount) {
		t.Fatalf("expected used amounts to stay reserved after restart, got %v", err)
	}
}

func TestValidatePixKey(t *testing.T) {
	valid := map[string]string{
		"52998224725":                          "CPF",
		"11222333000181":                       "CNPJ",
		"+5511999998888":                       "PHONE",
		"ana.souza+pix@example.com.br":         "EMAIL",
		"123e4567-e89b-12d3-a456-426614174000": "RANDOM",
	}
	for key, keyType := range valid {
		if err := validatePixKey(keyType, key); err != nil {
			t.Errorf("%s %q rejected: %v", keyType, key, err)
		}
	}

	invalid := []struct{ keyType, key string }{
		{"CPF", "52998224724"},     // wrong check digit
		{"CPF", "11111111111"},     // repeated digits
		{"CPF", "529.982.247-25"},  // punctuation
		{"CNPJ", "11222333000182"}, // wrong check digit
		{"PHONE", "11999998888"},   // missing +55
		{"EMAIL", "not-an-email"},
		{"EMAIL", "ana @example.com"}, // space
		{"RANDOM", "not-a-uuid"},
		{"EMAIL", strings.Repeat("a", 71) + "@ex.com"}, // 78 characters
	}
	for _, tc := range invalid {
		if err := validatePixKey(tc.keyType, tc.key); err == nil {
			t.Errorf("%s %q accepted", tc.keyType, tc.key)
		}
	}
}

func TestConfigPairsSandboxPixWithTestnetOnly(t *testing.T) {
	env := map[string]string{
		"WARPPAY_LISTEN_ADDR": "127.0.0.1:0", "WARPPAY_BIN_DIR": "bin", "WARPPAY_FRONTEND_DIR": "dist",
		"WARPPAY_EXPLORER_TX_URL": "https://polygonscan.com/tx/", "WARPPAY_FEE_CENTS": "100",
		"WARPPAY_MIN_PAYOUT_CENTS": "350", "WARPPAY_MAX_AMOUNT_CENTS": "100000", "WARPPAY_CONFIRMATIONS": "5",
		"WARPPAY_DEPOSIT_TAG_MAX": "999", "WARPPAY_MAX_OPEN_FLOWS": "20", "WARPPAY_DEPOSIT_TIMEOUT_SECS": "1800",
		"WARPPAY_MAX_FLOW_SECS": "3600", "WARPPAY_LOG_LEVEL": "info", "WARPPAY_PIX_EXPIRES_SECS": "1800",
		"WARPPAY_PAYOUT_TIMEOUT_SECS": "120", "WARPPAY_BROADCAST_TIMEOUT_SECS": "120",
		"WARPPAY_CONFIRMATION_TIMEOUT_SECS": "600", "WARPPAY_POLL_INTERVAL_MS": "4000",
		"WARPPAY_PIX_SANDBOX": "true", "POLYGON_CHAIN_ID": "137",
		"WARPPAY_STATE_DIR": "state", "WARPPAY_STREAM_WRITE_TIMEOUT_MS": "1000",
	}
	for name, value := range env {
		t.Setenv(name, value)
	}
	if _, err := loadConfig(); err == nil || !strings.Contains(err.Error(), "WARPPAY_PIX_SANDBOX must be true on a testnet") {
		t.Fatalf("sandbox PIX with mainnet USDT must be refused, got %v", err)
	}

	t.Setenv("POLYGON_CHAIN_ID", "80002")
	if _, err := loadConfig(); err != nil {
		t.Fatalf("sandbox on Amoy must be accepted: %v", err)
	}

	t.Setenv("WARPPAY_PIX_SANDBOX", "false")
	if _, err := loadConfig(); err == nil {
		t.Fatal("real PIX with testnet tokens must be refused")
	}

	t.Setenv("WARPPAY_PIX_SANDBOX", "true")
	t.Setenv("WARPPAY_MAX_FLOW_SECS", "600")
	if _, err := loadConfig(); err == nil {
		t.Fatal("a flow limit shorter than the sell steps must be refused")
	}
}
