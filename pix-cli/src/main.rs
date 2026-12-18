//! pix-cli: create a PIX charge and watch it until it is paid, or send a PIX payout.
//!
//! Events go to stdout as JSON Lines; logs go to stderr.
//! Exit codes: 0 = successful command, 1 = operation failed, 2 = invalid arguments,
//! 3 = charge expired, 4 = order lookup returned no record.

mod abacatepay_client;
mod models;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::DateTime;
use clap::{Parser, Subcommand, ValueEnum};
use common::{
    emit, init_tracing, now_ms, parsed_env, provider_http_timeout, report_failure, request_span,
    required_env, timed,
};
use serde_json::json;
use tracing::Instrument;

use abacatepay_client::{AbacatePayClient, PayoutLookup};
use models::{
    ChargeMetadata, CreatePayload, CreateRequest, PayoutData, PayoutRequest, PayoutStatus,
    PixDestination, PixStatus,
};

const EXIT_ERROR: u8 = 1;
const EXIT_EXPIRED: u8 = 3;
const EXIT_NOT_FOUND: u8 = 4;
const MILLIS_PER_SECOND: i64 = 1000;
const TEST_KEY_PREFIX: &str = "abc_dev_";
const LIVE_KEY_PREFIX: &str = "abc_prod_";
const MIN_PIX_PAYOUT_CENTS: u64 = 100;
const MIN_CHARGE_EXPIRY_SECONDS: u32 = 300;

#[derive(Parser)]
#[command(
    name = "pix-cli",
    about = "Create and watch AbacatePay PIX charges and payouts"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a PIX charge and poll until it is paid or expires.
    CreateAndWatch(CreateAndWatchArgs),
    /// Send a PIX payout to a PIX key and poll until it completes or fails.
    Payout(PayoutArgs),
    /// Look up a charge by AbacatePay ID or by the order ID.
    CheckStatus(ChargeStatusArgs),
    /// Look up a PIX transfer by AbacatePay ID or by the order ID.
    CheckPayout(PayoutStatusArgs),
}

#[derive(Parser)]
struct ChargeStatusArgs {
    #[arg(
        long,
        required_unless_present = "external_id",
        conflicts_with = "external_id"
    )]
    charge_id: Option<String>,
    #[arg(long)]
    external_id: Option<String>,
}

#[derive(Parser)]
struct PayoutStatusArgs {
    #[arg(
        long,
        required_unless_present = "external_id",
        conflicts_with = "external_id"
    )]
    payout_id: Option<String>,
    #[arg(long)]
    external_id: Option<String>,
}

#[derive(Parser)]
struct CreateAndWatchArgs {
    #[arg(long)]
    amount_cents: u64,
    /// Our order id, sent to AbacatePay as `externalId`.
    #[arg(long)]
    external_id: String,
    #[arg(long)]
    description: Option<String>,
    #[arg(long)]
    expires_in_secs: u32,
    #[arg(long)]
    poll_interval_ms: u64,
    /// Dev mode only: ask AbacatePay to simulate the payment right after creating it.
    #[arg(long)]
    sandbox: bool,
}

#[derive(Parser)]
struct PayoutArgs {
    #[arg(long)]
    amount_cents: u64,
    #[arg(long, value_enum)]
    pix_key_type: PixKeyType,
    /// Our order id, sent to AbacatePay as `externalId`.
    #[arg(long)]
    external_id: String,
    #[arg(long)]
    description: Option<String>,
    #[arg(long)]
    poll_interval_ms: u64,
    #[arg(long)]
    timeout_secs: u64,
}

#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "UPPER")]
enum PixKeyType {
    Email,
    Cpf,
    Cnpj,
    Phone,
    Random,
}

impl PixKeyType {
    fn as_str(self) -> &'static str {
        match self {
            PixKeyType::Email => "EMAIL",
            PixKeyType::Cpf => "CPF",
            PixKeyType::Cnpj => "CNPJ",
            PixKeyType::Phone => "PHONE",
            PixKeyType::Random => "RANDOM",
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let dotenv_result = std::env::var_os("WARPPAY_MANAGED_PROCESS")
        .is_none()
        .then(dotenvy::dotenv);
    init_tracing();
    if let Some(Err(e)) = dotenv_result {
        if !e.not_found() {
            tracing::warn!(".env exists but could not be loaded");
        }
    }

    let cli = Cli::parse();
    async {
        match run(cli).await {
            Ok(code) => code,
            Err(error) => {
                report_failure(&error, json!({}));
                ExitCode::from(EXIT_ERROR)
            }
        }
    }
    .instrument(request_span())
    .await
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let base_url = required_env("ABACATEPAY_BASE_URL")?;
    let sandbox = parsed_env("WARPPAY_PIX_SANDBOX")?;
    let api_key = required_env("ABACATEPAY_API_KEY")?;
    check_key_mode(&api_key, sandbox)?;
    let client = AbacatePayClient::new(api_key, &base_url, sandbox, provider_http_timeout()?)?;
    match cli.command {
        Command::CreateAndWatch(args) => {
            if args.sandbox != sandbox {
                bail!("--sandbox must match WARPPAY_PIX_SANDBOX");
            }
            create_and_watch(&client, RetryPolicy::from_env()?, args).await
        }
        Command::Payout(args) => {
            if sandbox {
                bail!("AbacatePay does not support third-party PIX transfers in test mode");
            }
            payout_and_watch(&client, RetryPolicy::from_env()?, args).await
        }
        Command::CheckStatus(args) => check_charge_status(&client, args, sandbox).await,
        Command::CheckPayout(args) => check_payout_status(&client, args, sandbox).await,
    }
}

fn check_key_mode(api_key: &str, sandbox: bool) -> Result<()> {
    let expected = if sandbox {
        TEST_KEY_PREFIX
    } else {
        LIVE_KEY_PREFIX
    };
    if api_key
        .strip_prefix(expected)
        .is_some_and(|suffix| !suffix.is_empty())
    {
        return Ok(());
    }
    bail!("ABACATEPAY_API_KEY does not match WARPPAY_PIX_SANDBOX");
}

async fn check_charge_status(
    client: &AbacatePayClient,
    args: ChargeStatusArgs,
    sandbox: bool,
) -> Result<ExitCode> {
    if let Some(id) = args.charge_id {
        let check = client.check(&id).await?;
        emit(json!({"event": "status", "transaction_id": id, "status": check.status.as_str()}));
        return Ok(ExitCode::SUCCESS);
    }
    let order_id = args.external_id.context("missing charge order id")?;
    let Some(charge) = client.find_charge(&order_id).await? else {
        emit(json!({"event": "charge_not_found"}));
        return Ok(ExitCode::from(EXIT_NOT_FOUND));
    };
    if charge.dev_mode != sandbox {
        bail!("charge environment does not match WARPPAY_PIX_SANDBOX");
    }
    emit(json!({
        "event": "status",
        "transaction_id": charge.id,
        "status": charge.status.as_str(),
        "amount_cents": charge.amount,
        "external_id": charge.order_id()?,
    }));
    Ok(ExitCode::SUCCESS)
}

async fn create_and_watch(
    client: &AbacatePayClient,
    retry: RetryPolicy,
    args: CreateAndWatchArgs,
) -> Result<ExitCode> {
    if args.amount_cents == 0 || args.poll_interval_ms == 0 || args.external_id.is_empty() {
        bail!("charge requires a positive amount, a poll interval, and an order id");
    }
    if args.expires_in_secs < MIN_CHARGE_EXPIRY_SECONDS {
        bail!("charge expiration is below the provider minimum");
    }
    let request = CreateRequest::pix(CreatePayload {
        amount: args.amount_cents,
        expires_in: args.expires_in_secs,
        description: args.description,
        metadata: ChargeMetadata {
            warppay_order_id: args.external_id.clone(),
        },
        external_id: args.external_id,
    });
    let (created, _) = timed("pix_create", client.create(&request)).await;
    let charge = created.context("failed to create PIX charge")?;
    if charge.dev_mode != args.sandbox || charge.amount != args.amount_cents {
        bail!("provider charge environment or amount does not match the request");
    }
    let expires_at = charge_expiry_ms(charge.expires_at.as_deref(), args.expires_in_secs);

    emit(json!({
        "event": "qrcode_created",
        "transaction_id": charge.id,
        "br_code": charge.br_code,
        "br_code_base64": charge.br_code_base64,
        "amount_cents": args.amount_cents,
        "expires_at": expires_at,
    }));

    if args.sandbox {
        with_retries("pix_simulate_payment", retry, || {
            client.simulate_payment(&charge.id)
        })
        .await
        .context("sandbox simulate-payment failed")?;
        tracing::info!(charge_id = %charge.id, "sandbox: simulated payment");
    }

    let watch = ChargeWatch {
        retry,
        charge_id: &charge.id,
        amount_cents: args.amount_cents,
        expires_at,
        poll_interval_ms: args.poll_interval_ms,
    };
    poll_charge_until_final(client, watch).await
}

/// The provider's expiry when it sends a valid one, otherwise `expires_in` from now.
fn charge_expiry_ms(provider_expires_at: Option<&str>, expires_in_secs: u32) -> i64 {
    let fallback = || now_ms() + i64::from(expires_in_secs) * MILLIS_PER_SECOND;
    let Some(raw) = provider_expires_at else {
        return fallback();
    };
    match DateTime::parse_from_rfc3339(raw) {
        Ok(expiry) => expiry.timestamp_millis(),
        Err(_) => {
            tracing::warn!("provider sent an invalid expiresAt; using expires_in");
            fallback()
        }
    }
}

struct ChargeWatch<'a> {
    retry: RetryPolicy,
    charge_id: &'a str,
    amount_cents: u64,
    expires_at: i64,
    poll_interval_ms: u64,
}

async fn poll_charge_until_final(
    client: &AbacatePayClient,
    watch: ChargeWatch<'_>,
) -> Result<ExitCode> {
    let mut stats = PollStats::start();
    let mut ticker = tokio::time::interval(Duration::from_millis(watch.poll_interval_ms));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Bounded by the charge expiry.
    loop {
        ticker.tick().await;
        let is_last_check = now_ms() >= watch.expires_at;

        let (checked, latency_ms) = timed(
            "pix_check_status",
            with_retries("pix_check_status", watch.retry, || {
                client.check(watch.charge_id)
            }),
        )
        .await;
        stats.record(latency_ms);
        match checked?.status {
            PixStatus::Paid => {
                emit(json!({
                    "event": "payment_confirmed",
                    "transaction_id": watch.charge_id,
                    "amount_cents": watch.amount_cents,
                    "confirmed_at": now_ms(),
                }));
                stats.emit_summary("paid", watch.charge_id);
                return Ok(ExitCode::SUCCESS);
            }
            PixStatus::Expired => {
                emit(json!({"event": "expired", "transaction_id": watch.charge_id}));
                stats.emit_summary("expired", watch.charge_id);
                return Ok(ExitCode::from(EXIT_EXPIRED));
            }
            PixStatus::Pending | PixStatus::Unknown if is_last_check => {
                bail!("provider has not reported a final charge status after expiry");
            }
            status @ (PixStatus::Pending | PixStatus::Unknown) => {
                tracing::debug!(status = status.as_str(), "charge still pending");
            }
        }
    }
}

async fn payout_and_watch(
    client: &AbacatePayClient,
    retry: RetryPolicy,
    args: PayoutArgs,
) -> Result<ExitCode> {
    if args.amount_cents < MIN_PIX_PAYOUT_CENTS
        || args.poll_interval_ms == 0
        || args.timeout_secs == 0
        || args.external_id.is_empty()
    {
        bail!("PIX transfer requires a valid amount, a poll interval, a timeout, and an order id");
    }
    let request = PayoutRequest {
        amount: args.amount_cents,
        external_id: args.external_id,
        description: args.description,
        pix: PixDestination {
            key: required_env("PAYOUT_PIX_KEY")?,
            key_type: args.pix_key_type.as_str(),
        },
    };

    // A lost response can be reconciled by the provider's externalId.
    let payout = client
        .create_payout(&request)
        .await
        .context("failed to send PIX")?;
    if payout.amount != request.amount || payout.external_id != request.external_id {
        bail!("provider transfer amount or order id does not match the request");
    }
    emit_payout("payout_created", &payout, false)?;
    if let Some(code) = report_final_payout(&payout, false)? {
        return Ok(code);
    }

    let watch = PayoutWatch {
        retry,
        payout: &payout,
        deadline: Instant::now() + Duration::from_secs(args.timeout_secs),
        poll_interval_ms: args.poll_interval_ms,
    };
    poll_payout_until_final(client, watch).await
}

struct PayoutWatch<'a> {
    retry: RetryPolicy,
    payout: &'a PayoutData,
    deadline: Instant,
    poll_interval_ms: u64,
}

async fn poll_payout_until_final(
    client: &AbacatePayClient,
    watch: PayoutWatch<'_>,
) -> Result<ExitCode> {
    let payout_id = watch.payout.id.as_str();
    let mut stats = PollStats::start();
    let mut ticker = tokio::time::interval(Duration::from_millis(watch.poll_interval_ms));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        ticker.tick().await;
        let is_last_check = Instant::now() >= watch.deadline;
        let (fetched, latency_ms) = timed(
            "pix_payout_get",
            with_retries("pix_payout_get", watch.retry, || {
                client.get_payout(PayoutLookup::ProviderId(payout_id))
            }),
        )
        .await;
        stats.record(latency_ms);
        let current = fetched?.context("provider could not find an acknowledged PIX transfer")?;
        if current.id != payout_id
            || current.amount != watch.payout.amount
            || current.external_id != watch.payout.external_id
        {
            bail!("provider returned details for a different PIX transfer");
        }
        if let Some(code) = report_final_payout(&current, false)? {
            stats.emit_summary(current.status.as_str(), payout_id);
            return Ok(code);
        }
        if is_last_check {
            tracing::warn!(
                payout_id,
                "payout still pending at timeout; final state unknown"
            );
            emit(json!({"event": "payout_timeout", "payout_id": payout_id}));
            stats.emit_summary("payout_timeout", payout_id);
            return Ok(ExitCode::from(EXIT_ERROR));
        }
    }
}

async fn check_payout_status(
    client: &AbacatePayClient,
    args: PayoutStatusArgs,
    sandbox: bool,
) -> Result<ExitCode> {
    let lookup = match (&args.payout_id, &args.external_id) {
        (Some(id), _) => PayoutLookup::ProviderId(id),
        (_, Some(id)) => PayoutLookup::ExternalId(id),
        _ => bail!("missing payout or order id"),
    };
    let Some(payout) = client.get_payout(lookup).await? else {
        emit(json!({"event": "payout_not_found"}));
        return Ok(ExitCode::from(EXIT_NOT_FOUND));
    };
    if args.payout_id.is_some_and(|id| id != payout.id)
        || args.external_id.is_some_and(|id| id != payout.external_id)
    {
        bail!("provider returned details for a different PIX transfer");
    }
    if let Some(code) = report_final_payout(&payout, sandbox)? {
        return Ok(code);
    }
    emit_payout("payout_pending", &payout, sandbox)?;
    Ok(ExitCode::SUCCESS)
}

fn report_final_payout(payout: &PayoutData, sandbox: bool) -> Result<Option<ExitCode>> {
    if payout.dev_mode != sandbox {
        bail!("transfer environment does not match WARPPAY_PIX_SANDBOX");
    }
    match payout.status {
        PayoutStatus::Completed => {
            emit_payout("payout_completed", payout, sandbox)?;
            Ok(Some(ExitCode::SUCCESS))
        }
        PayoutStatus::Failed => {
            tracing::warn!(payout_id = %payout.id, "payout failed at the provider");
            emit_payout("payout_failed", payout, sandbox)?;
            Ok(Some(ExitCode::from(EXIT_ERROR)))
        }
        PayoutStatus::Pending | PayoutStatus::Unknown => Ok(None),
    }
}

fn emit_payout(event: &str, payout: &PayoutData, sandbox: bool) -> Result<()> {
    if payout.dev_mode != sandbox {
        bail!("transfer environment does not match WARPPAY_PIX_SANDBOX");
    }
    let net = payout
        .amount
        .checked_sub(payout.platform_fee)
        .context("provider fee exceeds the transfer amount")?;
    emit(json!({
        "event": event,
        "payout_id": payout.id,
        "amount_cents": payout.amount,
        "status": payout.status.as_str(),
        "payout_provider_fee_cents": payout.platform_fee,
        "payout_net_cents": net,
    }));
    Ok(())
}

/// Latency numbers for the `summary` event at the end of a polling loop.
struct PollStats {
    started: Instant,
    polls: u64,
    total_latency_ms: u64,
}

impl PollStats {
    fn start() -> Self {
        Self {
            started: Instant::now(),
            polls: 0,
            total_latency_ms: 0,
        }
    }

    fn record(&mut self, latency_ms: u64) {
        self.polls += 1;
        self.total_latency_ms = self.total_latency_ms.saturating_add(latency_ms);
    }

    fn emit_summary(&self, outcome: &str, transaction_id: &str) {
        emit(json!({
            "event": "summary",
            "transaction_id": transaction_id,
            "outcome": outcome,
            "total_elapsed_ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "polls": self.polls,
            "avg_check_latency_ms": self.total_latency_ms.checked_div(self.polls).unwrap_or(0),
        }));
    }
}

/// How read-only or idempotent provider calls are retried, from PIX_RETRY_ATTEMPTS and
/// PIX_RETRY_BACKOFF_MS (the first wait; each later one doubles).
#[derive(Clone, Copy)]
struct RetryPolicy {
    attempts: u32,
    first_backoff: Duration,
}

impl RetryPolicy {
    fn from_env() -> Result<Self> {
        Ok(Self {
            attempts: parsed_env("PIX_RETRY_ATTEMPTS")?,
            first_backoff: Duration::from_millis(parsed_env("PIX_RETRY_BACKOFF_MS")?),
        })
    }
}

/// Retry a read-only or idempotent call with exponential backoff before giving up.
async fn with_retries<F, Fut, T>(call: &str, retry: RetryPolicy, mut operation: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut backoff = retry.first_backoff;
    let mut attempt = 1;
    loop {
        match operation().await {
            Ok(value) => return Ok(value),
            Err(e) if attempt < retry.attempts => {
                tracing::warn!(call, attempt, error = %e, "attempt failed, backing off");
                tokio::time::sleep(backoff).await;
                backoff *= 2;
                attempt += 1;
            }
            Err(e) => return Err(e.context(format!("{call} failed after {attempt} attempts"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_keys_from_a_different_environment() {
        assert!(check_key_mode("abc_dev_fixture", true).is_ok());
        assert!(check_key_mode("abc_prod_fixture", false).is_ok());
        assert!(check_key_mode("abc_dev_fixture", false).is_err());
        assert!(check_key_mode("abc_prod_fixture", true).is_err());
        assert!(check_key_mode("abc_dev_", true).is_err());
        assert!(check_key_mode("test", true).is_err());
    }

    #[test]
    fn expiry_uses_provider_value_when_valid() {
        assert_eq!(
            charge_expiry_ms(Some("2026-07-04T22:00:00Z"), 1800),
            1_783_202_400_000
        );
    }

    #[test]
    fn expiry_falls_back_to_expires_in() {
        let before = now_ms();
        let expiry = charge_expiry_ms(Some("not a date"), 60);
        assert!(expiry >= before + 60_000 && expiry <= now_ms() + 60_000);
    }
}
