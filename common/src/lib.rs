//! Shared pieces for the PIX and crypto CLIs.
//!
//! Every CLI talks to the backend over stdout as JSON Lines (one event per line).
//! Logs are JSON too, but go to stderr, so stdout stays clean and parseable.

use std::io::Write;
use std::time::Instant;

use serde_json::{json, Value};

/// Set by the backend on every child process so CLI logs can be joined with its own.
const REQUEST_ID_ENV: &str = "WARPPAY_REQUEST_ID";

/// JSON logs to stderr, filtered by `RUST_LOG`.
pub fn init_tracing() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .with_current_span(true)
        .init();
}

/// Span that tags every log line of this run with the backend's request id.
pub fn request_span() -> tracing::Span {
    let request_id = std::env::var(REQUEST_ID_ENV).unwrap_or_else(|_| "standalone".to_string());
    tracing::info_span!("request", request_id)
}

/// Current Unix time in milliseconds (UTC). The only clock the CLIs read.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Write one event to stdout as a single JSON line, stamped with `emitted_at`, and flush
/// right away so the backend sees it in real time.
pub fn emit(mut event: Value) {
    if let Some(fields) = event.as_object_mut() {
        fields.insert("emitted_at".into(), json!(now_ms()));
    }
    let mut stdout = std::io::stdout().lock();
    if let Err(e) = writeln!(stdout, "{event}").and_then(|_| stdout.flush()) {
        tracing::error!(error = %e, "failed to write event to stdout");
    }
}

/// Log the whole error chain to stderr, then emit an `error` event for the backend.
/// `details` must be a JSON object; its fields are copied onto the event.
pub fn report_failure(error: &anyhow::Error, details: Value) {
    tracing::error!(error = format!("{error:?}"), details = %details, "command failed");
    emit_error(format!("{error:#}"), details);
}

/// Emit an `error` event without logging (for expected business failures already described
/// by `details`, e.g. an empty hot wallet).
pub fn emit_error(message: impl std::fmt::Display, details: Value) {
    let mut event = json!({ "event": "error", "message": message.to_string() });
    if let (Some(fields), Some(extra)) = (event.as_object_mut(), details.as_object()) {
        fields.extend(extra.clone());
    }
    emit(event);
}

/// Run a future inside a named span and log how long it took. Returns the output and the
/// elapsed milliseconds, so callers can also report latency in their events.
pub async fn timed<F, T>(span_name: &'static str, operation: F) -> (T, u64)
where
    F: std::future::Future<Output = T>,
{
    use tracing::Instrument;
    let started = Instant::now();
    let output = operation
        .instrument(tracing::info_span!("op", name = span_name))
        .await;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::info!(name = span_name, elapsed_ms, "completed");
    (output, elapsed_ms)
}

/// Read a required environment variable; empty counts as missing.
pub fn required_env(name: &str) -> anyhow::Result<String> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(anyhow::anyhow!("{name} is not set")),
    }
}

/// Read a required environment variable and parse it, e.g. a chain id or a timeout.
pub fn parsed_env<T>(name: &str) -> anyhow::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let raw = required_env(name)?;
    raw.parse()
        .map_err(|e| anyhow::anyhow!("{name} has an invalid value: {e}"))
}

/// Upper bound for any single HTTP call to a provider, so a hung request cannot block a
/// polling loop past its deadline.
pub fn provider_http_timeout() -> anyhow::Result<std::time::Duration> {
    parsed_env("PROVIDER_HTTP_TIMEOUT_MS").map(std::time::Duration::from_millis)
}
