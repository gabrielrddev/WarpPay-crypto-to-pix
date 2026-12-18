//! Request/response models for the AbacatePay v2 API. Amounts are in centavos.

use serde::{Deserialize, Serialize};

/// Standard AbacatePay response envelope: `{ data, success, error }`. On failure the
/// whole body is kept for the logs, so `error` is not modeled.
#[derive(Debug, Deserialize)]
pub struct ApiEnvelope<T> {
    pub data: Option<T>,
    #[serde(default)]
    pub success: bool,
}

/// Body for `POST /transparents/create`: `{ "method": "PIX", "data": { ... } }`.
#[derive(Debug, Serialize)]
pub struct CreateRequest {
    pub method: &'static str,
    pub data: CreatePayload,
}

impl CreateRequest {
    pub fn pix(data: CreatePayload) -> Self {
        Self {
            method: "PIX",
            data,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CreatePayload {
    pub amount: u64,
    #[serde(rename = "expiresIn")]
    pub expires_in: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "externalId")]
    pub external_id: String,
}

/// Charge status. Unknown values from the API land in `Unknown(raw)` instead of failing
/// to parse, so a new status never breaks polling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PixStatus {
    Pending,
    Paid,
    Expired,
    Unknown(String),
}

impl PixStatus {
    pub fn as_str(&self) -> &str {
        match self {
            PixStatus::Pending => "PENDING",
            PixStatus::Paid => "PAID",
            PixStatus::Expired => "EXPIRED",
            PixStatus::Unknown(raw) => raw,
        }
    }
}

impl<'de> Deserialize<'de> for PixStatus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "PENDING" => PixStatus::Pending,
            "PAID" => PixStatus::Paid,
            "EXPIRED" => PixStatus::Expired,
            _ => PixStatus::Unknown(raw),
        })
    }
}

/// Fields we use from `POST /transparents/create` -> `data`.
#[derive(Debug, Deserialize)]
pub struct CreateData {
    pub id: String,
    #[serde(rename = "brCode")]
    pub br_code: String,
    #[serde(rename = "brCodeBase64")]
    pub br_code_base64: String,
    /// RFC 3339; converted to Unix ms as soon as it is read.
    #[serde(rename = "expiresAt")]
    pub expires_at: Option<String>,
}

/// Fields we use from `GET /transparents/check` -> `data`.
#[derive(Debug, Deserialize)]
pub struct CheckData {
    pub status: PixStatus,
}

/// Body for `POST /payouts/create`. `externalId` carries our order id.
// No `Debug`: it holds the customer's PIX key and must never end up in a log.
#[derive(Serialize)]
pub struct PayoutRequest {
    pub amount: u64,
    #[serde(rename = "externalId")]
    pub external_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "pixKey")]
    pub pix_key: String,
    #[serde(rename = "pixKeyType")]
    pub pix_key_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayoutStatus {
    Pending,
    Completed,
    Failed,
    Unknown(String),
}

impl PayoutStatus {
    pub fn as_str(&self) -> &str {
        match self {
            PayoutStatus::Pending => "PENDING",
            PayoutStatus::Completed => "COMPLETED",
            PayoutStatus::Failed => "FAILED",
            PayoutStatus::Unknown(raw) => raw,
        }
    }
}

impl<'de> Deserialize<'de> for PayoutStatus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "PENDING" => PayoutStatus::Pending,
            "COMPLETED" => PayoutStatus::Completed,
            "FAILED" => PayoutStatus::Failed,
            _ => PayoutStatus::Unknown(raw),
        })
    }
}

/// Fields we use from `POST /payouts/create` and `GET /payouts/get` -> `data`.
#[derive(Debug, Deserialize)]
pub struct PayoutData {
    pub id: String,
    pub status: PayoutStatus,
    pub amount: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_create_response_envelope() {
        let body = r#"{
            "data": {
                "id": "pix_char_123456",
                "status": "PENDING",
                "brCode": "00020101...",
                "brCodeBase64": "data:image/png;base64,AAAA",
                "expiresAt": "2026-07-04T22:00:00Z"
            },
            "success": true,
            "error": null
        }"#;
        let envelope: ApiEnvelope<CreateData> = serde_json::from_str(body).unwrap();
        assert!(envelope.success);
        let charge = envelope.data.unwrap();
        assert_eq!(charge.id, "pix_char_123456");
        assert_eq!(charge.br_code, "00020101...");
        assert_eq!(charge.expires_at.as_deref(), Some("2026-07-04T22:00:00Z"));
    }

    #[test]
    fn parses_paid_check_and_unknown_fallback() {
        let paid: ApiEnvelope<CheckData> =
            serde_json::from_str(r#"{"data":{"status":"PAID"},"success":true}"#).unwrap();
        assert_eq!(paid.data.unwrap().status, PixStatus::Paid);

        let refunded: ApiEnvelope<CheckData> =
            serde_json::from_str(r#"{"data":{"status":"REFUNDED"},"success":true}"#).unwrap();
        let check = refunded.data.unwrap();
        assert_eq!(check.status, PixStatus::Unknown("REFUNDED".into()));
        assert_eq!(check.status.as_str(), "REFUNDED");
    }
}
