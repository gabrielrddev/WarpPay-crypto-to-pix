//! pix-cli: create a PIX charge and watch it until it is paid, or send a PIX payout.
//!
//! Events go to stdout as JSON Lines; logs go to stderr.
//! Exit codes: 0 = paid / payout completed, 3 = charge expired, 1 = any error
//! (2 is left to clap for bad arguments).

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

use abacatepay_client::AbacatePayClient;
use models::{CreatePayload, CreateRequest, PayoutRequest, PayoutStatus, PixStatus};

const EXIT_ERROR: u8 = 1;
const EXIT_EXPIRED: u8 = 3;
const MILLIS_PER_SECOND: i64 = 1000;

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
    /// Print the current status of a charge (manual debugging).
    CheckStatus {
        #[arg(long)]
        charge_id: String,
    },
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
    /// Destination PIX key. Read from the environment so it never shows up in `ps`.
    #[arg(long, env = "PAYOUT_PIX_KEY", hide_env_values = true)]
    pix_key: String,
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
    let dotenv_result = dotenvy::dotenv();
    init_tracing();
    if let Err(e) = dotenv_result {
        if !e.not_found() {
            tracing::warn!(error = %e, ".env exists but could not be loaded");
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
    if base_url.ends_with('/') {
        bail!("ABACATEPAY_BASE_URL must not end with /");
    }
    let client = AbacatePayClient::new(
        required_env("ABACATEPAY_API_KEY")?,
        base_url,
        provider_http_timeout()?,
    )?;
    match cli.command {
        Command::CreateAndWatch(args) => {
            create_and_watch(&client, RetryPolicy::from_env()?, args).await
        }
        Command::Payout(args) => payout_and_watch(&client, RetryPolicy::from_env()?, args).await,
        Command::CheckStatus { charge_id } => {
            let check = client.check(&charge_id).await?;
            emit(
                json!({"event": "status", "transaction_id": charge_id, "status": check.status.as_str()}),
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

async fn create_and_watch(
    client: &AbacatePayClient,
    retry: RetryPolicy,
    args: CreateAndWatchArgs,
) -> Result<ExitCode> {
    let request = CreateRequest::pix(CreatePayload {
        amount: args.amount_cents,
        expires_in: args.expires_in_secs,
        description: args.description,
        external_id: args.external_id,
    });
    let (created, _) = timed("pix_create", client.create(&request)).await;
    let charge = created.context("failed to create PIX charge")?;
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
        Err(e) => {
            tracing::warn!(expires_at = raw, error = %e, "provider sent an invalid expiresAt; using expires_in");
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
        if now_ms() >= watch.expires_at {
            emit(json!({"event": "expired", "transaction_id": watch.charge_id}));
            stats.emit_summary("expired", watch.charge_id);
            return Ok(ExitCode::from(EXIT_EXPIRED));
        }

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
            status @ (PixStatus::Pending | PixStatus::Unknown(_)) => {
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
    let request = PayoutRequest {
        amount: args.amount_cents,
        external_id: args.external_id,
        description: args.description,
        pix_key: args.pix_key,
        pix_key_type: args.pix_key_type.as_str().to_string(),
    };

    // Not retried: if the request went through but the response was lost, a retry could
    // pay the customer twice.
    let (created, _) = timed("pix_payout_create", client.create_payout(&request)).await;
    let payout = created.context("failed to create payout")?;
    emit(json!({
        "event": "payout_created",
        "payout_id": payout.id,
        "amount_cents": payout.amount,
        "status": payout.status.as_str(),
    }));

    let watch = PayoutWatch {
        retry,
        payout_id: &payout.id,
        deadline: Instant::now() + Duration::from_secs(args.timeout_secs),
        poll_interval_ms: args.poll_interval_ms,
    };
    poll_payout_until_final(client, watch).await
}

struct PayoutWatch<'a> {
    retry: RetryPolicy,
    payout_id: &'a str,
    deadline: Instant,
    poll_interval_ms: u64,
}

async fn poll_payout_until_final(
    client: &AbacatePayClient,
    watch: PayoutWatch<'_>,
) -> Result<ExitCode> {
    let payout_id = watch.payout_id;
    let mut stats = PollStats::start();
    let mut ticker = tokio::time::interval(Duration::from_millis(watch.poll_interval_ms));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        ticker.tick().await;
        if Instant::now() >= watch.deadline {
            tracing::warn!(
                payout_id,
                "payout still pending at timeout; final state unknown"
            );
            emit(json!({"event": "payout_timeout", "payout_id": payout_id}));
            stats.emit_summary("payout_timeout", payout_id);
            return Ok(ExitCode::from(EXIT_ERROR));
        }

        let (fetched, latency_ms) = timed(
            "pix_payout_get",
            with_retries("pix_payout_get", watch.retry, || {
                client.get_payout(payout_id)
            }),
        )
        .await;
        stats.record(latency_ms);
        let current = fetched?;
        match current.status {
            PayoutStatus::Completed => {
                emit(
                    json!({"event": "payout_completed", "payout_id": payout_id, "amount_cents": current.amount}),
                );
                stats.emit_summary("payout_completed", payout_id);
                return Ok(ExitCode::SUCCESS);
            }
            PayoutStatus::Failed => {
                tracing::warn!(payout_id = %payout_id, "payout failed at the provider");
                emit(json!({"event": "payout_failed", "payout_id": payout_id}));
                stats.emit_summary("payout_failed", payout_id);
                return Ok(ExitCode::from(EXIT_ERROR));
            }
            status @ (PayoutStatus::Pending | PayoutStatus::Unknown(_)) => {
                tracing::debug!(status = status.as_str(), "payout still pending");
            }
        }
    }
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
