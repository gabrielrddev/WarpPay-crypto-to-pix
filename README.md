# WarpPay

Swap Brazilian reais (PIX) for USDT on Polygon, and back.

- **Buy:** you pay a PIX QR code, the app sends USDT to your wallet.
- **Sell:** you send USDT to the app's wallet, the app pays you over PIX.

I built this over two weekends out of technical curiosity: I wanted to see how fast a
PIX ⇄ crypto round trip can be when every step is streamed live to the screen. It is a
study project, not a production service.

## How it works

```
browser ──POST──▶ Go backend ──runs──▶ pix-cli    (Rust) ──▶ AbacatePay (PIX)
   ▲                   │      ──runs──▶ crypto-cli (Rust) ──▶ Polygon (USDT)
   └──── live events ──┘
```

- **pix-cli** creates and checks PIX charges. Real sales use AbacatePay's [Send Pix API](https://docs.abacatepay.com/pages/pix/create) to pay a third-party key.
- **crypto-cli** converts BRL to USDT at the live CoinGecko rate and sends it, or waits
  for an incoming USDT deposit.
- **backend** records each order, adds a fixed service fee, and streams the progress
  and elapsed time to the browser.
- **frontend** (Svelte) shows the PIX code or deposit instructions next to the live
  timeline. It can reopen an order after a dropped connection or browser reload.

Each CLI prints one JSON event per line on stdout and its logs on stderr, so the
backend just reads lines. Money stays in integer centavos and token units the whole way
through, and the exchange rate is kept as exact decimal text, never as a float.

On a buy, the app fixes the USDT amount before creating the PIX charge. It checks the
wallet's available funds and estimated gas before charging, then checks again before
sending. On a sell, the app adds a few token units to the quote to identify the deposit
in the shared wallet. Every reserved amount stays claimed across restarts. An on-time
deposit needs a matching transfer in a canonical Polygon receipt before a PIX is sent.
When all amounts near a quote have been used, the app refuses the new sale before
showing deposit instructions.

## Run it

You need Rust, Go 1.23+ and Node 20+.

```bash
cp .env.example .env   # fill in the keys
./run.sh               # builds everything, then open http://localhost:8080
```

The example runs on Polygon Amoy with a test ERC-20, a throwaway wallet, and an
AbacatePay v2 test key with `TRANSPARENT:CREATE` and `TRANSPARENT:READ`. Checkout
payment is simulated by AbacatePay. A sale's PIX is simulated locally after the Amoy
deposit is confirmed. The backend binds to loopback and the live PIX adapter requires
production credentials and HTTPS. Real PIX transfers require `WITHDRAW:CREATE` and
`WITHDRAW:READ` as well.

### Order recovery

Keep `WARPPAY_STATE_DIR` on persistent local storage outside the frontend directory.
The backend locks the directory while running and writes private order files. The
browser keeps the current order's random token, which is also the credential for
checking and recovering that order. The PIX destination is encrypted while a live
sale is pending and removed from the current record after settlement.

After an interruption, the order's **Verificar ordem** action checks the provider
and resumes a step when its state can be established. The Polygon CLI waits for the
signed transfer to be saved before broadcasting it. If the network has no record of
the hash, recovery can publish the same signed transaction. PIX transfers keep the
same provider idempotency key on retry. Keep the same provider credentials, wallet,
token, and confirmation settings until pending orders settle.

## Tests

```bash
cargo test --workspace
(cd backend && go test -race ./...)
(cd frontend && npm run build)
```

## Operating limits

This is a single-machine study project. There are no customer accounts, refunds, or
operator dashboard. Keep the browser token until the order settles. Deposits received
after expiry and transfers the providers cannot reconcile need manual review. Do not
put this server behind a public proxy.
