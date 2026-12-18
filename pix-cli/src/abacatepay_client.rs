//! Thin HTTP client for AbacatePay v2. Auth via `Authorization: Bearer <key>`.

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use reqwest::Client;

use crate::models::{ApiEnvelope, CheckData, CreateData, CreateRequest, PayoutData, PayoutRequest};

pub struct AbacatePayClient {
    http: Client,
    api_key: String,
    base_url: String,
}

impl AbacatePayClient {
    pub fn new(api_key: String, base_url: String, timeout: Duration) -> Result<Self> {
        let http = Client::builder()
            .timeout(timeout)
            .build()
            .context("failed to build the AbacatePay HTTP client")?;
        Ok(Self {
            http,
            api_key,
            base_url,
        })
    }

    /// `POST /transparents/create`: create a PIX charge.
    pub async fn create(&self, request: &CreateRequest) -> Result<CreateData> {
        let response = self
            .http
            .post(format!("{}/transparents/create", self.base_url))
            .bearer_auth(&self.api_key)
            .json(request)
            .send()
            .await
            .context("create request failed")?;
        Self::parse_response(response, "create", ProviderBody::Log).await
    }

    /// `GET /transparents/check?id=`: current charge status.
    pub async fn check(&self, charge_id: &str) -> Result<CheckData> {
        let response = self
            .http
            .get(format!("{}/transparents/check", self.base_url))
            .bearer_auth(&self.api_key)
            .query(&[("id", charge_id)])
            .send()
            .await
            .context("check request failed")?;
        Self::parse_response(response, "check", ProviderBody::Log).await
    }

    /// `POST /payouts/create`: send a PIX payout to any PIX key.
    pub async fn create_payout(&self, request: &PayoutRequest) -> Result<PayoutData> {
        let response = self
            .http
            .post(format!("{}/payouts/create", self.base_url))
            .bearer_auth(&self.api_key)
            .json(request)
            .send()
            .await
            .context("payout create request failed")?;
        Self::parse_response(response, "payout create", ProviderBody::Withhold).await
    }

    /// `GET /payouts/get?id=`: current payout status.
    pub async fn get_payout(&self, payout_id: &str) -> Result<PayoutData> {
        let response = self
            .http
            .get(format!("{}/payouts/get", self.base_url))
            .bearer_auth(&self.api_key)
            .query(&[("id", payout_id)])
            .send()
            .await
            .context("payout get request failed")?;
        Self::parse_response(response, "payout get", ProviderBody::Withhold).await
    }

    /// `POST /transparents/simulate-payment`: dev mode only. Marks the charge as paid
    /// without a real PIX, so the whole flow can run end to end.
    pub async fn simulate_payment(&self, charge_id: &str) -> Result<()> {
        self.http
            .post(format!("{}/transparents/simulate-payment", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&serde_json::json!({ "id": charge_id }))
            .send()
            .await
            .context("simulate-payment request failed")?
            .error_for_status()
            .context("simulate-payment returned HTTP error")?;
        Ok(())
    }

    /// Read the response. With `ProviderBody::Log`, a failure keeps the provider's body: that is
    /// where AbacatePay explains which field failed validation. It ends up in our logs only.
    async fn parse_response<T: serde::de::DeserializeOwned>(
        response: reqwest::Response,
        call: &str,
        body_policy: ProviderBody,
    ) -> Result<T> {
        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("failed to read {call} response body"))?;
        let loggable_body = match body_policy {
            ProviderBody::Log => body.as_str(),
            ProviderBody::Withhold => "<withheld: may contain the PIX key>",
        };
        if !status.is_success() {
            return Err(anyhow!("{call} returned HTTP {status}: {loggable_body}"));
        }
        let envelope: ApiEnvelope<T> = serde_json::from_str(&body)
            .with_context(|| format!("failed to decode {call} response: {loggable_body}"))?;
        if !envelope.success {
            return Err(anyhow!("{call} returned success=false: {loggable_body}"));
        }
        envelope
            .data
            .ok_or_else(|| anyhow!("{call} response is missing `data`"))
    }
}

/// Whether a failed response body may go into our error logs. Payout responses can echo
/// the customer's PIX key (often a CPF or phone number), so they are withheld.
#[derive(Clone, Copy)]
enum ProviderBody {
    Log,
    Withhold,
}
