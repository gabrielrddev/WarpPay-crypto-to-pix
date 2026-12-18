package main

import (
	"context"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const syntheticPixKey = "recipient@example.com"

func TestOrderTokenPreventsReplayingABuy(t *testing.T) {
	cfg := testConfig(t.TempDir())
	cfg.stateDir = filepath.Join(t.TempDir(), "orders")
	marker := filepath.Join(cfg.binDir, "send-calls")
	writeFakeCLI(t, cfg.binDir, "pix-cli", `echo '{"event":"payment_confirmed","amount_cents":10100}'`)
	writeFakeCLI(t, cfg.binDir, "crypto-cli", `
case "$1" in
    quote-usdt)
        [ "$4" = '--check-funding-to' ] || exit 1
        echo '{"event":"usdt_quoted","quoted_usdt_base_units":"12450000"}' ;;
    send-usdt)
        [ "$2 $3" = '--expected-base-units 12450000' ] || exit 1
        echo '{"event":"tx_prepared","signed_transfer":"a7fe5673af","tx_hash":"`+testTxHash+`"}'
        IFS= read -r ack && [ "$ack" = 'broadcast `+testTxHash+`' ] || exit 1
        echo sent >> `+marker+`
        exit 1 ;;
    check-transfer) echo '{"event":"tx_unknown","tx_hash":"`+testTxHash+`"}'; exit 3 ;;
    publish-transfer)
        [ "$(cat)" = 'a7fe5673af' ] || exit 1
        echo '{"event":"tx_confirmed","tx_hash":"`+testTxHash+`"}' ;;
esac`)

	token := nextToken()
	body := `{"amount_cents":10000,"to_address":"` + validAddress + `"}`
	t.Run("initial request", func(t *testing.T) {
		a := newTestApp(t, cfg)
		first := sendJSON(a, context.Background(), "/api/buy", body, token)
		if !strings.Contains(first.Body.String(), `"reason":"needs_review"`) {
			t.Fatalf("expected interrupted transfer, got %s", first.Body)
		}
		if strings.Contains(first.Body.String(), "a7fe5673af") {
			t.Fatal("signed transfer leaked in the event stream")
		}
		duplicate := sendJSON(a, context.Background(), "/api/buy", body, token)
		if duplicate.Code != http.StatusConflict {
			t.Fatalf("duplicate checkout returned %d", duplicate.Code)
		}
	})
	t.Run("reopen and verify instead of resending", func(t *testing.T) {
		a := newTestApp(t, cfg)
		if wrong := orderRequest(a, http.MethodGet, nextToken()); wrong.Code != http.StatusNotFound {
			t.Fatalf("unexpected order disclosed: %d", wrong.Code)
		}
		if before := orderRequest(a, http.MethodGet, token); !strings.Contains(before.Body.String(), `"state":"needs_review"`) {
			t.Fatalf("order didn't survive restart: %s", before.Body)
		}
		reconcileTestOrder(t, a, token)
		sends, err := os.ReadFile(marker)
		if err != nil || string(sends) != "sent\n" {
			t.Fatalf("expected exactly one transfer attempt, got %q (%v)", sends, err)
		}
	})
}

func TestPayoutRecoveryReusesExternalIDAndKeepsPIXKeyPrivate(t *testing.T) {
	cfg := testConfig(t.TempDir())
	a := newTestApp(t, cfg)
	watchArgs := filepath.Join(cfg.binDir, "watch-args")
	marker := filepath.Join(cfg.binDir, "original-payout")
	writeFakeCLI(t, cfg.binDir, "crypto-cli", fakeSellCrypto(watchArgs))
	writeFakeCLI(t, cfg.binDir, "pix-cli", `
case "$1" in
    check-payout)
        echo '{"event":"payout_not_found"}'
        exit 4 ;;
    payout)
        [ "$PAYOUT_PIX_KEY" = '`+syntheticPixKey+`' ] || exit 1
        if [ -e `+marker+` ]; then
            [ "$(cat `+marker+`)" = "$*" ] || exit 1
            echo '{"event":"payout_completed","amount_cents":900,"payout_net_cents":820}'
        else
            echo "$*" > `+marker+`
            exit 1
        fi ;;
esac`)

	token := nextToken()
	body := `{"amount_cents":1000,"pix_key":"` + syntheticPixKey + `","pix_key_type":"EMAIL"}`
	sendJSON(a, context.Background(), "/api/sell", body, token)
	entry, _, err := a.orders.load(orderKey(token))
	if err != nil || entry.SealedPixKey == "" || entry.State != orderNeedsReview {
		t.Fatalf("payout recovery data unavailable: state=%s err=%v", entry.State, err)
	}
	raw, err := os.ReadFile(a.orders.path(orderKey(token)))
	if err != nil || strings.Contains(string(raw), syntheticPixKey) || strings.Contains(string(raw), token) {
		t.Fatalf("private input found in storage or store unavailable: %v", err)
	}

	reconcileTestOrder(t, a, token)
	entry, _, err = a.orders.load(orderKey(token))
	if err != nil || entry.SealedPixKey != "" || readEventInteger(entry.Receipt, "payout_net_cents") != "820" {
		t.Fatalf("final payout was not recorded and scrubbed: state=%s err=%v", entry.State, err)
	}
}

func TestSandboxSellCompletesWithoutRunningPIX(t *testing.T) {
	cfg := testConfig(t.TempDir())
	cfg.pixSandbox = true
	a := newTestApp(t, cfg)
	writeFakeCLI(t, cfg.binDir, "crypto-cli", fakeSellCrypto(filepath.Join(cfg.binDir, "watch-args")))
	body := `{"amount_cents":1000,"pix_key":"` + syntheticPixKey + `","pix_key_type":"EMAIL"}`
	stream := postJSON(t, a, context.Background(), "/api/sell", body)
	if !strings.Contains(stream, `"payout_net_cents":900`) || !strings.Contains(stream, `"simulated":true`) || !strings.Contains(stream, `"success":true`) {
		t.Fatalf("unexpected simulated settlement: %s", stream)
	}
}

func TestStorageFailureDoesNotAuthorizeBroadcast(t *testing.T) {
	cfg := testConfig(t.TempDir())
	cfg.stateDir = filepath.Join(t.TempDir(), "orders")
	a := newTestApp(t, cfg)
	marker := filepath.Join(cfg.binDir, "broadcast")
	writeFakeCLI(t, cfg.binDir, "pix-cli", `echo '{"event":"payment_confirmed","amount_cents":10100}'`)
	writeFakeCLI(t, cfg.binDir, "crypto-cli", `
case "$1" in
    quote-usdt) echo '{"event":"usdt_quoted","quoted_usdt_base_units":"12450000"}' ;;
    send-usdt)
        mv `+cfg.stateDir+` `+cfg.stateDir+`.offline
        echo '{"event":"tx_prepared","signed_transfer":"a7fe5673af","tx_hash":"`+testTxHash+`"}'
        IFS= read -r ack && touch `+marker+` ;;
esac`)

	body := `{"amount_cents":10000,"to_address":"` + validAddress + `"}`
	stream := postJSON(t, a, context.Background(), "/api/buy", body)
	if !strings.Contains(stream, "could not be updated") {
		t.Fatalf("missing storage failure message: %s", stream)
	}
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("unexpected broadcast marker state: %v", err)
	}
}

func TestNonLocalHostCannotAccessAPI(t *testing.T) {
	request := httptest.NewRequest(http.MethodGet, "http://example.invalid/api/order", http.NoBody)
	recorder := httptest.NewRecorder()
	requireLocalHost(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {
		t.Error("unexpected request passed host validation")
	})).ServeHTTP(recorder, request)
	if recorder.Code != http.StatusForbidden {
		t.Fatalf("got HTTP %d", recorder.Code)
	}
}

func orderRequest(a *app, method, token string) *httptest.ResponseRecorder {
	request := httptest.NewRequest(method, "/api/order", http.NoBody)
	request.Header.Set(orderHeader, token)
	recorder := httptest.NewRecorder()
	if method == http.MethodPost {
		a.handleReconcile(recorder, request)
	} else {
		a.handleOrder(recorder, request)
	}
	return recorder
}

func reconcileTestOrder(t *testing.T, a *app, token string) {
	t.Helper()
	recorder := orderRequest(a, http.MethodPost, token)
	if recorder.Code != http.StatusAccepted {
		t.Fatalf("reconciliation returned HTTP %d: %s", recorder.Code, recorder.Body)
	}
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		snapshot := orderRequest(a, http.MethodGet, token)
		if strings.Contains(snapshot.Body.String(), `"state":"completed"`) {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("reconciliation did not complete")
}
