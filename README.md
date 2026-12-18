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

- **pix-cli** creates a PIX charge and waits until it is paid, or sends a PIX payout.
- **crypto-cli** converts BRL to USDT at the live CoinGecko rate and sends it, or waits
  for an incoming USDT deposit.
- **backend** runs the two CLIs in order, adds a fixed service fee, and streams every
  step to the browser with how long it took.
- **frontend** (Svelte) shows the QR code or the deposit address, a live timeline and a
  receipt at the end.

Each CLI prints one JSON event per line on stdout and its logs on stderr, so the
backend just reads lines. Money stays in integer centavos and token units the whole way
through, and the exchange rate is kept as exact decimal text, never as a float.

When you sell, the app quotes your amount in USDT and then asks for that quote plus a
few millionths of a USDT, picked so that no two open orders wait for the same amount.
A deposit can only settle the order it was meant for, so it has to match the amount shown
exactly and arrive before the order expires; anything else waits for a manual refund.

## Run it

You need Rust, Go 1.23+ and Node 20+.

```bash
cp .env.example .env   # fill in the keys
./run.sh               # builds everything, then open http://localhost:8080
```

The example config runs on the Polygon Amoy testnet with an AbacatePay dev-mode key,
so PIX payments are simulated and no real money moves. The backend refuses to start
with simulated PIX on Polygon mainnet, and it listens on localhost only.

## Tests

```bash
cargo test --workspace
(cd backend && go test -race ./...)
```

## Not included on purpose

There are no user accounts, and open orders live only in memory, so a restart forgets
them. Before this could handle real customers it would need authentication, a database
with every order and its state, and a way to resume a half-finished order.
