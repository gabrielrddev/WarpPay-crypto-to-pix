//! crypto-cli: send USDT on Polygon for a BRL amount, quote a BRL amount in USDT, or wait
//! for an incoming USDT deposit of an exact amount.
//!
//! Events go to stdout as JSON Lines; logs go to stderr.
//! Exit codes: 0 = done / confirmed, 3 = expired deposit or pending status, 1 = any error
//! (2 is left to clap for bad arguments).

mod exchange_rate;
mod models;
mod polygon_client;

use std::io::Read;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use alloy::consensus::TxEnvelope;
use alloy::eips::eip2718::Encodable2718;
use alloy::primitives::utils::format_units;
use alloy::primitives::{hex, Address, TxHash, U256};
use anyhow::{anyhow, ensure, Context, Result};
use clap::{Args, Parser, ValueEnum};
use common::{
    emit, emit_error, init_tracing, now_ms, parsed_env, provider_http_timeout, request_span,
    required_env, timed,
};
use serde_json::json;
use tracing::Instrument;

use exchange_rate::{brl_cents_to_token_units, CoinGeckoRateProvider, Rate};
use models::parse_evm_address;
use polygon_client::{
    IncomingTransfer, PolygonClient, PolygonSettings, PreparedTx, TransferExpectation, TxState,
};

const EXIT_ERROR: u8 = 1;
const EXIT_NOT_CONFIRMED: u8 = 3;
const RPC_URL_ENV: &str = "ALCHEMY_RPC_URL_POLYGON";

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
    /// Send USDT using a saved quote or a BRL amount.
    #[command(name = "send-usdt")]
    Send(SendUsdtArgs),
    /// Quote a BRL amount in USDT.
    #[command(name = "quote-usdt")]
    Quote(QuoteUsdtArgs),
    /// Sell flow, step 2: wait for a deposit of exactly that many units to our wallet.
    #[command(name = "watch-usdt")]
    Watch(WatchUsdtArgs),
    /// Verify a previously broadcast transfer without signing or broadcasting anything.
    CheckTransfer(CheckTransferArgs),
    /// Re-submit the exact signed transfer read from stdin after checking the saved order.
    PublishTransfer(PublishTransferArgs),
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
    #[arg(long, required_unless_present = "expected_base_units", conflicts_with = "expected_base_units", value_parser = clap::value_parser!(u64).range(1..))]
    amount_brl_cents: Option<u64>,
    /// Units from a quote created before payment. This skips exchange rate lookup.
    #[arg(long, value_parser = parse_positive_units)]
    expected_base_units: Option<u128>,
    #[arg(long)]
    to_address: String,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    confirmations: u64,
    #[command(flatten)]
    rate: RateArgs,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    broadcast_timeout_secs: u64,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    poll_interval_ms: u64,
}

#[derive(Parser)]
struct CheckTransferArgs {
    #[arg(long)]
    tx_hash: TxHash,
    #[arg(long)]
    to_address: String,
    #[arg(long, value_parser = parse_positive_units)]
    expected_base_units: u128,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    confirmations: u64,
}

#[derive(Parser)]
struct PublishTransferArgs {
    #[command(flatten)]
    transfer: CheckTransferArgs,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    broadcast_timeout_secs: u64,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    poll_interval_ms: u64,
}

#[derive(Parser)]
struct QuoteUsdtArgs {
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    amount_brl_cents: u64,
    /// Require enough USDT and POL to transfer the quoted amount to this address.
    #[arg(long, value_parser = parse_evm_address)]
    check_funding_to: Option<Address>,
    #[command(flatten)]
    rate: RateArgs,
}

#[derive(Parser)]
struct WatchUsdtArgs {
    /// Exact deposit to wait for, in token units.
    #[arg(long, value_parser = parse_positive_units)]
    expected_base_units: u128,
    /// Start at the saved block when resuming an existing order.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    from_block: Option<u64>,
    /// Unix milliseconds. A transfer mined at or after this instant cannot settle the order.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    deposit_expires_at_ms: Option<i64>,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    confirmations: u64,
    /// How long the customer has to send the deposit.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    deposit_timeout_secs: u64,
    /// Extra time for confirmations once the deposit is seen, so a deposit that lands
    /// late in the window is not reported as missing.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    confirmation_timeout_secs: u64,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    poll_interval_ms: u64,
}

#[tokio::main]
async fn main() -> ExitCode {
    let dotenv_result = std::env::var_os("WARPPAY_MANAGED_PROCESS")
        .is_none()
        .then(dotenvy::dotenv);
    init_tracing();
    if let Some(Err(e)) = dotenv_result {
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
            Command::CheckTransfer(args) => check_transfer(args).await,
            Command::PublishTransfer(args) => publish_transfer(args).await,
        };
        outcome.unwrap_or_else(|error| {
            log_command_error(&error);
            ExitCode::from(EXIT_ERROR)
        })
    }
    .instrument(request_span())
    .await
}

async fn send_usdt(args: SendUsdtArgs) -> Result<ExitCode> {
    let to = parse_evm_address(&args.to_address)?;
    let deadline_duration = Duration::from_secs(args.broadcast_timeout_secs);
    deadline_after(deadline_duration)?;
    let client = connect_from_env().await?;
    let amount = match args.expected_base_units {
        Some(units) => U256::from(units),
        None => {
            let cents = args.amount_brl_cents.context("missing BRL amount")?;
            let quote = quote_brl(&client, cents, &args.rate).await?;
            let amount = U256::from(quote.units);
            emit(json!({
                "event": "conversion_calculated",
                "amount_brl_cents": cents,
                "exchange_rate": quote.rate.to_string(),
                "rate_source": quote.rate_source,
                "amount_usdt": human_amount(amount, quote.decimals)?,
                "amount_usdt_base_units": quote.units.to_string(),
                "decimals": quote.decimals,
                "to_address": to.to_string(),
            }));
            amount
        }
    };

    let Some(prepared) = prepare_funded_transfer(&client, to, amount).await? else {
        return Ok(ExitCode::from(EXIT_ERROR));
    };
    let signed = client.sign_transfer(prepared).await?;
    let tx_hash = *signed.tx_hash();
    if std::env::var_os("WARPPAY_MANAGED_PROCESS").is_some() {
        emit(json!({
            "event": "tx_prepared", "tx_hash": tx_hash.to_string(),
            "signed_transfer": hex::encode(signed.encoded_2718()),
        }));
        wait_for_broadcast_ack(std::io::stdin().lock(), tx_hash)?;
    }
    let wait = ConfirmationWait {
        tx_hash,
        expected: TransferExpectation {
            sender: client.address(),
            recipient: to,
            value: amount,
        },
        required: args.confirmations,
        deposit_expires_at: None,
        deadline: deadline_after(deadline_duration)?,
        poll_interval: Duration::from_millis(args.poll_interval_ms),
    };
    broadcast_and_watch(&client, signed, &wait).await
}

async fn broadcast_and_watch(
    client: &PolygonClient,
    signed: TxEnvelope,
    wait: &ConfirmationWait,
) -> Result<ExitCode> {
    let tx_hash = wait.tx_hash;
    let broadcast_hash = client.send(signed).await?;
    ensure!(
        broadcast_hash == tx_hash,
        "RPC returned a different signed transaction hash"
    );
    emit(json!({"event": "tx_broadcasted", "tx_hash": tx_hash.to_string()}));
    match wait_for_confirmations(client, wait).await? {
        Confirmation::Final(state) => Ok(report_transfer_state(tx_hash, state)),
        Confirmation::TimedOut => {
            tracing::warn!(%tx_hash, "transaction not confirmed before timeout; it may still be mined");
            emit_error(
                "transaction not confirmed before timeout",
                json!({"event_kind": "broadcast_timeout", "tx_hash": tx_hash.to_string()}),
            );
            Ok(ExitCode::from(EXIT_ERROR))
        }
    }
}

async fn publish_transfer(args: PublishTransferArgs) -> Result<ExitCode> {
    const MAX_SIGNED_TRANSFER_HEX: u64 = 2048;
    let mut input = String::new();
    std::io::stdin()
        .take(MAX_SIGNED_TRANSFER_HEX)
        .read_to_string(&mut input)
        .context("read saved signed transfer")?;
    ensure!(
        (input.len() as u64) < MAX_SIGNED_TRANSFER_HEX,
        "saved transfer exceeds its size limit"
    );
    let raw = hex::decode(input.trim()).context("invalid saved transfer encoding")?;
    let recipient = parse_evm_address(&args.transfer.to_address)?;
    let client = connect_from_env().await?;
    let expected = TransferExpectation {
        sender: client.address(),
        recipient,
        value: U256::from(args.transfer.expected_base_units),
    };
    let signed = client.verify_signed_transfer(&raw, args.transfer.tx_hash, &expected)?;
    let wait = ConfirmationWait {
        tx_hash: args.transfer.tx_hash,
        expected,
        required: args.transfer.confirmations,
        deposit_expires_at: None,
        deadline: deadline_after(Duration::from_secs(args.broadcast_timeout_secs))?,
        poll_interval: Duration::from_millis(args.poll_interval_ms),
    };
    broadcast_and_watch(&client, signed, &wait).await
}

fn wait_for_broadcast_ack(mut input: impl std::io::Read, tx_hash: TxHash) -> Result<()> {
    let expected = format!("broadcast {tx_hash}\n");
    let mut received = vec![0; expected.len()];
    input
        .read_exact(&mut received)
        .context("read durable broadcast acknowledgement")?;
    ensure!(
        received == expected.as_bytes(),
        "invalid broadcast acknowledgement"
    );
    Ok(())
}

async fn check_transfer(args: CheckTransferArgs) -> Result<ExitCode> {
    let recipient = parse_evm_address(&args.to_address)?;
    let client = connect_from_env().await?;
    let expected = TransferExpectation {
        sender: client.address(),
        recipient,
        value: U256::from(args.expected_base_units),
    };
    let state = client
        .transaction_state(args.tx_hash, &expected, args.confirmations, None)
        .await?;
    match state {
        TxState::Pending => {
            let event = if client.transaction_known(args.tx_hash).await? {
                "tx_pending"
            } else {
                "tx_unknown"
            };
            emit(json!({"event": event, "tx_hash": args.tx_hash.to_string()}));
            Ok(ExitCode::from(EXIT_NOT_CONFIRMED))
        }
        TxState::AwaitingConfirmations {
            confirmations,
            block,
        } => {
            emit(
                json!({"event": "tx_pending", "tx_hash": args.tx_hash.to_string(), "confirmations": confirmations, "block_number": block}),
            );
            Ok(ExitCode::from(EXIT_NOT_CONFIRMED))
        }
        state => Ok(report_transfer_state(args.tx_hash, state)),
    }
}

fn report_transfer_state(tx_hash: TxHash, state: TxState) -> ExitCode {
    let (event, block, exit) = match state {
        TxState::Mined {
            confirmations,
            block,
        } => {
            emit(
                json!({"event": "tx_confirmed", "tx_hash": tx_hash.to_string(), "confirmations": confirmations, "block_number": block}),
            );
            return ExitCode::SUCCESS;
        }
        TxState::Reverted { block } => ("tx_reverted", block, EXIT_ERROR),
        TxState::TransferMismatch { block } => ("tx_transfer_mismatch", block, EXIT_ERROR),
        TxState::Pending | TxState::AwaitingConfirmations { .. } => {
            return ExitCode::from(EXIT_NOT_CONFIRMED)
        }
    };
    tracing::warn!(%tx_hash, block, event, "outgoing transfer did not complete");
    emit(json!({"event": event, "tx_hash": tx_hash.to_string(), "block_number": block}));
    ExitCode::from(exit)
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
    if let Some(recipient) = args.check_funding_to {
        let amount = U256::from(quote.units);
        if prepare_funded_transfer(&client, recipient, amount)
            .await?
            .is_none()
        {
            return Ok(ExitCode::from(EXIT_ERROR));
        }
    }
    emit(json!({
        "event": "usdt_quoted",
        "amount_brl_cents": args.amount_brl_cents,
        "exchange_rate": quote.rate.to_string(),
        "rate_source": quote.rate_source,
        "quoted_usdt_base_units": quote.units.to_string(),
        "amount_usdt_base_units": quote.units.to_string(),
        "amount_usdt": human_amount(U256::from(quote.units), quote.decimals)?,
        "decimals": quote.decimals,
    }));
    Ok(ExitCode::SUCCESS)
}

async fn watch_usdt(args: WatchUsdtArgs) -> Result<ExitCode> {
    let deposit_duration = Duration::from_secs(args.deposit_timeout_secs);
    let confirmation_duration = Duration::from_secs(args.confirmation_timeout_secs);
    let scan_duration = if args.deposit_expires_at_ms.is_some() {
        deposit_duration
    } else {
        deposit_duration
            .checked_add(confirmation_duration)
            .context("deposit scan duration overflow")?
    };
    deadline_after(scan_duration)?;
    deadline_after(confirmation_duration)?;
    let batch_blocks: u64 = parsed_env("WARPPAY_POLYGON_LOG_BATCH_BLOCKS")?;
    ensure!(
        batch_blocks > 0,
        "WARPPAY_POLYGON_LOG_BATCH_BLOCKS must be positive"
    );
    let client = connect_from_env().await?;
    let (decimals, _) = timed("polygon_token_decimals", client.token_decimals()).await;
    let decimals = decimals?;
    let expected = U256::from(args.expected_base_units);
    let receive_address = client.address();

    let first_block = match args.from_block {
        Some(block) => block,
        None => client
            .current_block()
            .await?
            .checked_add(1)
            .context("block height overflow")?,
    };
    let expires_at = match args.deposit_expires_at_ms {
        Some(timestamp) => timestamp,
        None => now_ms()
            .checked_add(i64::try_from(deposit_duration.as_millis())?)
            .context("deposit expiry overflows milliseconds")?,
    };

    emit(json!({
        "event": "awaiting_deposit",
        "receive_address": receive_address.to_string(),
        "expected_usdt": human_amount(expected, decimals)?,
        "expected_usdt_base_units": args.expected_base_units.to_string(),
        "from_block": first_block,
        "deposit_expires_at": expires_at,
    }));

    let poll_interval = Duration::from_millis(args.poll_interval_ms);
    let scan = DepositScan {
        receive_address,
        expected,
        first_block,
        deadline: deadline_after(scan_duration)?,
        poll_interval,
        confirmations: args.confirmations,
        batch_blocks,
        expires_at,
    };
    let Some(deposit) = wait_for_deposit(&client, &scan).await? else {
        emit(json!({"event": "deposit_timeout", "receive_address": receive_address.to_string()}));
        return Ok(ExitCode::from(EXIT_NOT_CONFIRMED));
    };
    emit(json!({
        "event": "deposit_detected",
        "tx_hash": deposit.tx_hash.to_string(),
        "received_usdt_base_units": deposit.value.to_string(),
        "block_number": deposit.block,
    }));

    let wait = ConfirmationWait {
        tx_hash: deposit.tx_hash,
        expected: TransferExpectation {
            sender: deposit.sender,
            recipient: receive_address,
            value: expected,
        },
        required: args.confirmations,
        deposit_expires_at: Some(expires_at),
        deadline: deadline_after(confirmation_duration)?,
        poll_interval,
    };
    let outcome = wait_for_confirmations(&client, &wait).await?;
    report_deposit_confirmation(&deposit, outcome)
}

fn report_deposit_confirmation(
    deposit: &IncomingTransfer,
    outcome: Confirmation,
) -> Result<ExitCode> {
    let tx_hash = deposit.tx_hash;
    match outcome {
        Confirmation::Final(TxState::Mined {
            confirmations,
            block,
        }) => {
            emit(json!({
                "event": "deposit_confirmed",
                "tx_hash": tx_hash.to_string(),
                "received_usdt_base_units": deposit.value.to_string(),
                "confirmations": confirmations,
                "block_number": block,
            }));
            Ok(ExitCode::SUCCESS)
        }
        // Transfer logs only come from successful transactions, so a reorg replaced it.
        Confirmation::Final(TxState::Reverted { block }) => {
            Err(anyhow!("deposit {} reverted in block {block}", tx_hash))
        }
        Confirmation::Final(TxState::TransferMismatch { block }) => Err(anyhow!(
            "deposit {tx_hash} does not match the order in canonical block {block}"
        )),
        Confirmation::TimedOut
        | Confirmation::Final(TxState::Pending | TxState::AwaitingConfirmations { .. }) => {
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
    confirmations: u64,
    batch_blocks: u64,
    expires_at: i64,
}

/// Polls for the expected deposit until it shows up (`Some`) or the deadline passes (`None`).
async fn wait_for_deposit(
    client: &PolygonClient,
    scan: &DepositScan,
) -> Result<Option<IncomingTransfer>> {
    let mut ticker = tokio::time::interval(scan.poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cursor = scan.first_block;
    loop {
        ticker.tick().await;
        ensure!(
            Instant::now() < scan.deadline,
            "deposit scan ran out of time before it reached a confirmed block after expiry"
        );
        let tip = client.current_block().await?;
        if cursor > tip {
            continue;
        }
        let batch_end = tip.min(cursor.saturating_add(scan.batch_blocks - 1));
        if let Some(transfer) = client
            .find_incoming_transfer(scan.receive_address, scan.expected, cursor, batch_end)
            .await?
        {
            return Ok(Some(transfer));
        }
        // Revisit the blocks that have not reached the configured confirmation depth.
        if let Some(confirmed_tip) = tip.checked_sub(scan.confirmations - 1) {
            let mature_end = batch_end.min(confirmed_tip);
            if mature_end >= cursor {
                if now_ms() >= scan.expires_at
                    && client.block_time_ms(mature_end).await? >= scan.expires_at
                {
                    return Ok(None);
                }
                cursor = mature_end.saturating_add(1);
            }
        }
    }
}

struct ConfirmationWait {
    tx_hash: TxHash,
    expected: TransferExpectation,
    required: u64,
    deposit_expires_at: Option<i64>,
    deadline: Instant,
    poll_interval: Duration,
}

enum Confirmation {
    Final(TxState),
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
        let state = client
            .transaction_state(
                wait.tx_hash,
                &wait.expected,
                wait.required,
                wait.deposit_expires_at,
            )
            .await?;
        match state {
            TxState::AwaitingConfirmations { confirmations, .. } => {
                tracing::debug!(confirmations, "mined, waiting for more confirmations");
            }
            TxState::Pending => tracing::debug!("still pending"),
            final_state => return Ok(Confirmation::Final(final_state)),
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
    ensure!(units > 0, "amount rounds to zero token units");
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
        rpc_url: required_env(RPC_URL_ENV)?,
        private_key: required_env("WALLET_PRIVATE_KEY")?,
        contract: parse_evm_address(&required_env("USDT_CONTRACT_ADDRESS_POLYGON")?)
            .context("invalid USDT_CONTRACT_ADDRESS_POLYGON")?,
        expected_chain_id: parsed_env("POLYGON_CHAIN_ID")?,
        http_timeout: provider_http_timeout()?,
    };
    let (client, _) = timed("polygon_connect", PolygonClient::connect(&settings)).await;
    client
}

fn log_command_error(error: &anyhow::Error) {
    let mut details = format!("{error:?}");
    if let Ok(endpoint) = required_env(RPC_URL_ENV) {
        details = redact_rpc_endpoint(details, &endpoint);
    }
    tracing::error!(error = %details, "crypto command failed");
    emit_error("crypto command failed", json!({}));
}

fn redact_rpc_endpoint(details: String, endpoint: &str) -> String {
    const MASKED_ENDPOINT: &str = "<Polygon RPC endpoint>";
    let details = details.replace(endpoint, MASKED_ENDPOINT);
    let Ok(normalized) = reqwest::Url::parse(endpoint) else {
        return details;
    };
    details.replace(normalized.as_str(), MASKED_ENDPOINT)
}

/// Token units as a decimal string, e.g. 18348624 with 6 decimals -> "18.348624".
fn human_amount(units: U256, decimals: u8) -> Result<String> {
    format_units(units, decimals).context("failed to format token amount")
}

fn parse_positive_units(input: &str) -> Result<u128> {
    let units = input
        .parse::<u128>()
        .context("expected integer token units")?;
    ensure!(units > 0, "token units must be positive");
    Ok(units)
}

fn deadline_after(duration: Duration) -> Result<Instant> {
    Instant::now()
        .checked_add(duration)
        .context("timeout exceeds clock range")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_requires_acknowledgement_of_the_signed_hash() {
        let hash = TxHash::repeat_byte(1);
        let ack = format!("broadcast {hash}\n");
        assert!(wait_for_broadcast_ack(ack.as_bytes(), hash).is_ok());
        assert!(wait_for_broadcast_ack(ack.as_bytes(), TxHash::repeat_byte(2)).is_err());
        assert!(wait_for_broadcast_ack(&b""[..], hash).is_err());
    }

    #[test]
    fn send_requires_one_positive_amount() {
        let args = [
            "crypto-cli",
            "send-usdt",
            "--to-address",
            "unused",
            "--confirmations",
            "5",
            "--broadcast-timeout-secs",
            "120",
            "--poll-interval-ms",
            "1000",
        ];
        for amount_args in [
            &[][..],
            &["--expected-base-units", "0"],
            &["--expected-base-units", "1", "--amount-brl-cents", "50"],
        ] {
            assert!(Cli::try_parse_from(args.iter().chain(amount_args)).is_err());
        }
        let locked = Cli::try_parse_from(args.iter().chain(&["--expected-base-units", "1234567"]))
            .expect("a locked amount does not require BRL or rate arguments");
        let Command::Send(send) = locked.command else {
            panic!("expected send command")
        };
        assert_eq!(send.expected_base_units, Some(1_234_567));
        assert!(send.amount_brl_cents.is_none());
    }

    #[test]
    fn masks_rpc_url_in_provider_errors() {
        let endpoint = "https://RPC.example.test/v2/synthetic-key";
        let error = "timed out while fetching https://rpc.example.test/v2/synthetic-key";
        assert_eq!(
            redact_rpc_endpoint(error.to_string(), endpoint),
            "timed out while fetching <Polygon RPC endpoint>"
        );
    }

    #[test]
    fn funding_check_destination_is_optional_and_must_be_nonzero() {
        let quote = ["crypto-cli", "quote-usdt", "--amount-brl-cents", "150"];
        let default = Cli::try_parse_from(quote).expect("default quote needs no recipient");
        let Command::Quote(default) = default.command else {
            panic!("expected quote command")
        };
        assert!(default.check_funding_to.is_none());

        let zero_address = "0x0000000000000000000000000000000000000000";
        assert!(Cli::try_parse_from(
            quote
                .into_iter()
                .chain(["--check-funding-to", zero_address])
        )
        .is_err());

        let recipient = Address::repeat_byte(1).to_string();
        let funded =
            Cli::try_parse_from(quote.into_iter().chain(["--check-funding-to", &recipient]))
                .expect("valid recipient enables funding check");
        let Command::Quote(funded) = funded.command else {
            panic!("expected quote command")
        };
        assert_eq!(funded.check_funding_to, Some(Address::repeat_byte(1)));
    }
}
