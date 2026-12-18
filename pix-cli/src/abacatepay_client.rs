//! Thin HTTP client for AbacatePay v2. Auth via `Authorization: Bearer <key>`.

use std::{net::IpAddr, time::Duration};

use anyhow::{anyhow, Context, Result};
use reqwest::{Client, StatusCode, Url};

use crate::models::{
    ApiEnvelope, ChargeLookup, CheckData, CreateData, CreateRequest, PayoutData, PayoutRequest,
};

// A charge may contain a base64 QR image, but responses still need a fixed upper bound.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub struct AbacatePayClient {
    http: Client,
    api_key: String,
    base_url: String,
}

impl AbacatePayClient {
    pub fn new(api_key: String, base_url: &str, sandbox: bool, timeout: Duration) -> Result<Self> {
        let url = validate_base_url(base_url, sandbox)?;
        let is_https = url.scheme() == "https";
        let mut builder = Client::builder()
            .timeout(timeout)
            .https_only(is_https)
            .redirect(reqwest::redirect::Policy::none());
        if !is_https {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .context("failed to build the AbacatePay HTTP client")?;
        Ok(Self {
            http,
            api_key,
            base_url: url.into(),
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
            .map_err(reqwest::Error::without_url)
            .context("create request failed")?;
        Self::parse_response(response, "create").await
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
            .map_err(reqwest::Error::without_url)
            .context("check request failed")?;
        Self::parse_response(response, "check").await
    }

    pub async fn find_charge(&self, external_id: &str) -> Result<Option<ChargeLookup>> {
        let response = self
            .http
            .get(format!("{}/transparents/list", self.base_url))
            .bearer_auth(&self.api_key)
            .query(&[
                ("externalId", external_id),
                ("method", "PIX_QRCODE"),
                ("limit", "2"),
            ])
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("charge lookup request failed")?;
        let mut charges: Vec<ChargeLookup> =
            Self::parse_response(response, "charge lookup").await?;
        if charges.len() > 1 {
            return Err(anyhow!(
                "provider returned multiple charges for the same order"
            ));
        }
        let Some(charge) = charges.pop() else {
            return Ok(None);
        };
        if charge.order_id()? != external_id {
            return Err(anyhow!("provider returned a charge for a different order"));
        }
        Ok(Some(charge))
    }

    /// `POST /pix/send`: send a PIX transfer to a third party.
    pub async fn create_payout(&self, request: &PayoutRequest) -> Result<PayoutData> {
        let response = self
            .http
            .post(format!("{}/pix/send", self.base_url))
            .bearer_auth(&self.api_key)
            .json(request)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("send PIX request failed")?;
        Self::parse_response(response, "send PIX").await
    }

    pub async fn get_payout(&self, lookup: PayoutLookup<'_>) -> Result<Option<PayoutData>> {
        let query = match lookup {
            PayoutLookup::ProviderId(id) => ("id", id),
            PayoutLookup::ExternalId(id) => ("externalId", id),
        };
        let response = self
            .http
            .get(format!("{}/pix/get", self.base_url))
            .bearer_auth(&self.api_key)
            .query(&[query])
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("PIX transfer lookup request failed")?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Self::parse_response(response, "PIX transfer lookup")
            .await
            .map(Some)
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
            .map_err(reqwest::Error::without_url)
            .context("simulate-payment request failed")?
            .error_for_status()
            .map_err(reqwest::Error::without_url)
            .context("simulate-payment returned HTTP error")?;
        Ok(())
    }

    async fn parse_response<T: serde::de::DeserializeOwned>(
        mut response: reqwest::Response,
        call: &str,
    ) -> Result<T> {
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow!("{call} returned HTTP {status}"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("failed to read {call} response body"))?
        {
            if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                return Err(anyhow!("{call} response body exceeded the maximum size"));
            }
            body.extend_from_slice(&chunk);
        }
        // Serde's error text can include the value of a malformed field.
        let envelope: ApiEnvelope<T> = serde_json::from_slice(&body).map_err(|error| {
            anyhow!(
                "{call} returned invalid data at line {}, column {}",
                error.line(),
                error.column()
            )
        })?;
        if !envelope.success {
            return Err(anyhow!("{call} returned success=false"));
        }
        envelope
            .data
            .ok_or_else(|| anyhow!("{call} response is missing `data`"))
    }
}

fn validate_base_url(raw: &str, sandbox: bool) -> Result<Url> {
    let url = Url::parse(raw).context("ABACATEPAY_BASE_URL must be an absolute URL")?;
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path().ends_with('/')
    {
        return Err(anyhow!("ABACATEPAY_BASE_URL must include a host and a path without a trailing slash, credentials, query, or fragment"));
    }
    let is_loopback_ip = url
        .host_str()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback());
    if url.scheme() != "https" && !(url.scheme() == "http" && sandbox && is_loopback_ip) {
        return Err(anyhow!(
            "ABACATEPAY_BASE_URL must use HTTPS; only a loopback IP can use HTTP in sandbox mode"
        ));
    }
    Ok(url)
}

pub enum PayoutLookup<'a> {
    ProviderId(&'a str),
    ExternalId(&'a str),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricts_plaintext_to_sandbox_on_loopback() {
        assert!(validate_base_url("https://api.abacatepay.com/v2", false).is_ok());
        assert!(validate_base_url("http://127.0.0.1:9000/v2", false).is_err());
        assert!(validate_base_url("http://127.0.0.1:9000/v2", true).is_ok());
        assert!(validate_base_url("http://[::1]:9000/v2", true).is_ok());
        assert!(validate_base_url("http://example.invalid/v2", true).is_err());
    }

    #[test]
    fn rejects_base_urls_with_credentials_query_or_fragment() {
        for url in [
            "https://username:password@example.invalid/v2",
            "https://example.invalid/v2?token=fixture",
            "https://example.invalid/v2#fixture",
        ] {
            assert!(validate_base_url(url, false).is_err());
        }
    }
}
