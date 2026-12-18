//! crypto-cli: send USDT on Polygon for a BRL amount, quote a BRL amount in USDT, or wait
//! for an incoming USDT deposit of an exact amount.
//!
//! Events go to stdout as JSON Lines; logs go to stderr.
//! Exit codes: 0 = done / confirmed, 3 = deposit not received in time, 1 = any error
//! (2 is left to clap for bad arguments).

mod exchange_rate;
mod models;
mod polygon_client;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use alloy::primitives::utils::format_units;
use alloy::primitives::{Address, TxHash, U256};
use anyhow::{anyhow, Context, Result};
use clap::{Args, Parser, ValueEnum};
use common::{
    emit, emit_error, init_tracing, parsed_env, provider_http_timeout, report_failure,
    request_span, required_env, timed,
};
use serde_json::json;
use tracing::Instrument;

use exchange_rate::{brl_cents_to_token_units, CoinGeckoRateProvider, Rate};
use models::parse_evm_address;
use polygon_client::{IncomingTransfer, PolygonClient, PolygonSettings, PreparedTx, TxState};

const EXIT_ERROR: u8 = 1;
const EXIT_DEPOSIT_TIMEOUT: u8 = 3;

#[derive(Parser)]
#[command(
    name = "crypto-cli",
    about = "Send and receive USDT on Polygon for BRL amounts"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Buy flow: convert BRL to USDT and send it to an address.
    #[command(name = "send-usdt")]
    Send(SendUsdtArgs),
    /// Sell flow, step 1: how many USDT units a BRL amount is worth right now.
    #[command(name = "quote-usdt")]
    Quote(QuoteUsdtArgs),
    /// Sell flow, step 2: wait for a deposit of exactly that many units to our wallet.
    #[command(name = "watch-usdt")]
    Watch(WatchUsdtArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum RateSource {
    /// Live USDT price in BRL from CoinGecko (falls back to `--manual-rate` if the API fails).
    Live,
    /// Rate given by the caller in `--manual-rate`.
    Manual,
}

#[derive(Args)]
struct RateArgs {
    #[arg(long, value_enum, default_value_t = RateSource::Live)]
    exchange_rate_source: RateSource,
    /// BRL per USDT, e.g. 5.45. Required for `manual`; fallback for `live`.
    #[arg(long)]
    manual_rate: Option<Rate>,
}

#[derive(Parser)]
struct SendUsdtArgs {
    #[arg(long)]
    amount_brl_cents: u64,
    #[arg(long)]
    to_address: String,
    #[arg(long)]
    confirmations: u64,
    #[command(flatten)]
    rate: RateArgs,
    #[arg(long)]
    broadcast_timeout_secs: u64,
    #[arg(long)]
    poll_interval_ms: u64,
}

#[derive(Parser)]
struct QuoteUsdtArgs {
    #[arg(long)]
    amount_brl_cents: u64,
    #[command(flatten)]
    rate: RateArgs,
}

#[derive(Parser)]
struct WatchUsdtArgs {
    /// Exact deposit to wait for, in token units. The backend makes it unique per open order.
    #[arg(long)]
    expected_base_units: u128,
    #[arg(long)]
    confirmations: u64,
    /// How long the customer has to send the deposit.
    #[arg(long)]
    deposit_timeout_secs: u64,
    /// Extra time for confirmations once the deposit is seen, so a deposit that lands
    /// late in the window is not reported as missing.
    #[arg(long)]
    confirmation_timeout_secs: u64,
    #[arg(long)]
    poll_interval_ms: u64,
}

#[tokio::main]
async fn main() -> ExitCode {
    let dotenv_result = dotenvy::dotenv();
    init_tracing();
    if let Err(e) = dotenv_result {
        if !e.not_found() {
            tracing::warn!(error = %e, ".env exists but could not be loaded");
        }
    }

    let cli = Cli::parse();
    async {
        let outcome = match cli.command {
            Command::Send(args) => send_usdt(args).await,
            Command::Quote(args) => quote_usdt(args).await,
            Command::Watch(args) => watch_usdt(args).await,
        };
        outcome.unwrap_or_else(|error| {
            report_failure(&error, json!({}));
            ExitCode::from(EXIT_ERROR)
        })
    }
    .instrument(request_span())
    .await
}

async fn send_usdt(args: SendUsdtArgs) -> Result<ExitCode> {
    let to = parse_evm_address(&args.to_address)?;
    let client = connect_from_env().await?;
    let quote = quote_brl(&client, args.amount_brl_cents, &args.rate).await?;
    let amount = U256::from(quote.units);
    emit(json!({
        "event": "conversion_calculated",
        "amount_brl_cents": args.amount_brl_cents,
        "exchange_rate": quote.rate.to_string(),
        "rate_source": quote.rate_source,
        "amount_usdt": human_amount(amount, quote.decimals)?,
        "amount_usdt_base_units": quote.units.to_string(),
        "decimals": quote.decimals,
        "to_address": to.to_string(),
    }));

    let Some(prepared) = prepare_funded_transfer(&client, to, amount).await? else {
        return Ok(ExitCode::from(EXIT_ERROR));
    };
    let nonce = prepared.nonce;
    let (tx_hash, _) = timed("polygon_broadcast_tx", client.send(prepared)).await;
    let tx_hash = tx_hash?;
    emit(json!({"event": "tx_broadcasted", "tx_hash": tx_hash.to_string(), "nonce": nonce}));

    let wait = ConfirmationWait {
        tx_hash,
        required: args.confirmations,
        deadline: Instant::now() + Duration::from_secs(args.broadcast_timeout_secs),
        poll_interval: Duration::from_millis(args.poll_interval_ms),
    };
    match wait_for_confirmations(&client, &wait).await? {
        Confirmation::Confirmed {
            confirmations,
            block,
        } => {
            emit(json!({
                "event": "tx_confirmed",
                "tx_hash": tx_hash.to_string(),
                "confirmations": confirmations,
                "block_number": block,
            }));
            Ok(ExitCode::SUCCESS)
        }
        Confirmation::Reverted { block } => {
            tracing::warn!(%tx_hash, block, "transfer reverted on-chain");
            emit_error(
                "transaction reverted on-chain",
                json!({"event_kind": "tx_reverted", "tx_hash": tx_hash.to_string(), "block_number": block}),
            );
            Ok(ExitCode::from(EXIT_ERROR))
        }
        Confirmation::TimedOut => {
            // ponytail: no gas bump / rebroadcast; the operator checks the tx hash by hand.
            tracing::warn!(%tx_hash, "transaction not confirmed before timeout; it may still be mined");
            emit_error(
                "transaction not confirmed before timeout",
                json!({"event_kind": "broadcast_timeout", "tx_hash": tx_hash.to_string()}),
            );
            Ok(ExitCode::from(EXIT_ERROR))
        }
    }
}

/// Builds the transfer only if the hot wallet holds enough USDT and enough POL for gas.
/// When it does not, it emits the reason and returns `None`.
async fn prepare_funded_transfer(
    client: &PolygonClient,
    to: Address,
    amount: U256,
) -> Result<Option<PreparedTx>> {
    // Token balance first: with too little USDT, gas estimation would revert anyway.
    let (token_balance, _) = timed("polygon_token_balance", client.token_balance()).await;
    let token_balance = token_balance?;
    if token_balance < amount {
        tracing::warn!(required = %amount, available = %token_balance, "hot wallet has too little USDT");
        emit_error(
            "insufficient USDT balance",
            json!({
                "event_kind": "insufficient_usdt_balance",
                "required_base_units": amount.to_string(),
                "available_base_units": token_balance.to_string(),
            }),
        );
        return Ok(None);
    }

    let (prepared, _) = timed("polygon_prepare_tx", client.prepare_transfer(to, amount)).await;
    let prepared = prepared?;
    let max_gas_cost = prepared.max_gas_cost();
    let (native_balance, _) = timed("polygon_native_balance", client.native_balance()).await;
    let native_balance = native_balance?;
    if native_balance < max_gas_cost {
        tracing::warn!(required = %max_gas_cost, available = %native_balance, "hot wallet has too little POL for gas");
        emit_error(
            "insufficient POL (gas) balance",
            json!({
                "event_kind": "insufficient_gas_balance",
                "required_wei": max_gas_cost.to_string(),
                "available_wei": native_balance.to_string(),
            }),
        );
        return Ok(None);
    }
    Ok(Some(prepared))
}

async fn quote_usdt(args: QuoteUsdtArgs) -> Result<ExitCode> {
    let client = connect_from_env().await?;
    let quote = quote_brl(&client, args.amount_brl_cents, &args.rate).await?;
    emit(json!({
        "event": "usdt_quoted",
        "amount_brl_cents": args.amount_brl_cents,
        "exchange_rate": quote.rate.to_string(),
        "rate_source": quote.rate_source,
        "quoted_usdt_base_units": quote.units.to_string(),
        "decimals": quote.decimals,
    }));
    Ok(ExitCode::SUCCESS)
}

async fn watch_usdt(args: WatchUsdtArgs) -> Result<ExitCode> {
    let client = connect_from_env().await?;
    let (decimals, _) = timed("polygon_token_decimals", client.token_decimals()).await;
    let decimals = decimals?;
    let expected = U256::from(args.expected_base_units);
    let receive_address = client.address();

    // Only blocks after this one count, so an older transfer can never settle this order.
    let (current_block, _) = timed("polygon_current_block", client.current_block()).await;
    let first_block = current_block? + 1;

    emit(json!({
        "event": "awaiting_deposit",
        "receive_address": receive_address.to_string(),
        "expected_usdt": human_amount(expected, decimals)?,
        "expected_usdt_base_units": args.expected_base_units.to_string(),
        "from_block": first_block,
    }));

    let poll_interval = Duration::from_millis(args.poll_interval_ms);
    let scan = DepositScan {
        receive_address,
        expected,
        first_block,
        deadline: Instant::now() + Duration::from_secs(args.deposit_timeout_secs),
        poll_interval,
    };
    let Some(deposit) = wait_for_deposit(&client, &scan).await? else {
        emit(json!({"event": "deposit_timeout", "receive_address": receive_address.to_string()}));
        return Ok(ExitCode::from(EXIT_DEPOSIT_TIMEOUT));
    };
    emit(json!({
        "event": "deposit_detected",
        "tx_hash": deposit.tx_hash.to_string(),
        "received_usdt_base_units": deposit.value.to_string(),
        "block_number": deposit.block,
    }));

    let wait = ConfirmationWait {
        tx_hash: deposit.tx_hash,
        required: args.confirmations,
        deadline: Instant::now() + Duration::from_secs(args.confirmation_timeout_secs),
        poll_interval,
    };
    let outcome = wait_for_confirmations(&client, &wait).await?;
    report_deposit_confirmation(deposit.tx_hash, outcome)
}

fn report_deposit_confirmation(tx_hash: TxHash, outcome: Confirmation) -> Result<ExitCode> {
    match outcome {
        Confirmation::Confirmed {
            confirmations,
            block,
        } => {
            emit(json!({
                "event": "deposit_confirmed",
                "tx_hash": tx_hash.to_string(),
                "confirmations": confirmations,
                "block_number": block,
            }));
            Ok(ExitCode::SUCCESS)
        }
        // Transfer logs only come from successful transactions, so a reorg replaced it.
        Confirmation::Reverted { block } => {
            Err(anyhow!("deposit {} reverted in block {block}", tx_hash))
        }
        Confirmation::TimedOut => {
            tracing::warn!(tx_hash = %tx_hash, "deposit seen but not confirmed in time; needs manual follow-up");
            emit_error(
                "deposit seen but not confirmed in time",
                json!({"event_kind": "deposit_unconfirmed", "tx_hash": tx_hash.to_string()}),
            );
            Ok(ExitCode::from(EXIT_ERROR))
        }
    }
}

struct DepositScan {
    receive_address: Address,
    expected: U256,
    first_block: u64,
    deadline: Instant,
    poll_interval: Duration,
}

/// Polls for the expected deposit until it shows up (`Some`) or the deadline passes (`None`).
async fn wait_for_deposit(
    client: &PolygonClient,
    scan: &DepositScan,
) -> Result<Option<IncomingTransfer>> {
    let mut ticker = tokio::time::interval(scan.poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        if Instant::now() >= scan.deadline {
            return Ok(None);
        }
        let (found, _) = timed(
            "polygon_scan_deposit",
            client.find_incoming_transfer(scan.receive_address, scan.expected, scan.first_block),
        )
        .await;
        if let Some(transfer) = found? {
            return Ok(Some(transfer));
        }
    }
}

struct ConfirmationWait {
    tx_hash: TxHash,
    required: u64,
    deadline: Instant,
    poll_interval: Duration,
}

enum Confirmation {
    Confirmed { confirmations: u64, block: u64 },
    Reverted { block: u64 },
    TimedOut,
}

async fn wait_for_confirmations(
    client: &PolygonClient,
    wait: &ConfirmationWait,
) -> Result<Confirmation> {
    let mut ticker = tokio::time::interval(wait.poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        if Instant::now() >= wait.deadline {
            return Ok(Confirmation::TimedOut);
        }
        let (state, _) = timed(
            "polygon_wait_confirmation",
            client.transaction_state(wait.tx_hash),
        )
        .await;
        match state? {
            TxState::Mined {
                confirmations,
                block,
            } if confirmations >= wait.required => {
                return Ok(Confirmation::Confirmed {
                    confirmations,
                    block,
                });
            }
            TxState::Mined { confirmations, .. } => {
                tracing::debug!(confirmations, "mined, waiting for more confirmations");
            }
            TxState::Pending => tracing::debug!("still pending"),
            TxState::Reverted { block } => return Ok(Confirmation::Reverted { block }),
        }
    }
}

struct Quote {
    rate: Rate,
    rate_source: &'static str,
    units: u128,
    decimals: u8,
}

async fn quote_brl(
    client: &PolygonClient,
    amount_brl_cents: u64,
    rate_args: &RateArgs,
) -> Result<Quote> {
    let (rate, rate_source) = resolve_rate(rate_args).await?;
    let (decimals, _) = timed("polygon_token_decimals", client.token_decimals()).await;
    let decimals = decimals?;
    let units = brl_cents_to_token_units(amount_brl_cents, rate, decimals)?;
    Ok(Quote {
        rate,
        rate_source,
        units,
        decimals,
    })
}

/// `live` asks CoinGecko and uses `--manual-rate` only if that fails; `manual` requires it.
async fn resolve_rate(rate_args: &RateArgs) -> Result<(Rate, &'static str)> {
    match rate_args.exchange_rate_source {
        RateSource::Manual => {
            let rate = rate_args
                .manual_rate
                .ok_or_else(|| anyhow!("--manual-rate is required for the manual source"))?;
            Ok((rate, "manual"))
        }
        RateSource::Live => {
            let provider = CoinGeckoRateProvider::new(
                required_env("COINGECKO_RATE_URL")?,
                provider_http_timeout()?,
            )?;
            let (fetched, _) = timed("coingecko_fetch_rate", provider.fetch_rate()).await;
            match (fetched, rate_args.manual_rate) {
                (Ok(rate), _) => Ok((rate, "coingecko")),
                (Err(e), Some(fallback)) => {
                    tracing::warn!(
                        error = format!("{e:#}"),
                        "live rate failed, using --manual-rate"
                    );
                    Ok((fallback, "manual_fallback"))
                }
                (Err(e), None) => {
                    Err(e.context("live rate failed and no --manual-rate fallback was given"))
                }
            }
        }
    }
}

async fn connect_from_env() -> Result<PolygonClient> {
    let settings = PolygonSettings {
        rpc_url: required_env("ALCHEMY_RPC_URL_POLYGON")?,
        private_key: required_env("WALLET_PRIVATE_KEY")?,
        contract: parse_evm_address(&required_env("USDT_CONTRACT_ADDRESS_POLYGON")?)
            .context("invalid USDT_CONTRACT_ADDRESS_POLYGON")?,
        expected_chain_id: parsed_env("POLYGON_CHAIN_ID")?,
        http_timeout: provider_http_timeout()?,
    };
    let (client, _) = timed("polygon_connect", PolygonClient::connect(&settings)).await;
    client
}

/// Token units as a decimal string, e.g. 18348624 with 6 decimals -> "18.348624".
fn human_amount(units: U256, decimals: u8) -> Result<String> {
    format_units(units, decimals).context("failed to format token amount")
}
