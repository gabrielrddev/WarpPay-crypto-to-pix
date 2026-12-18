//! Request/response models for the AbacatePay v2 API. Amounts are in centavos.

use serde::{Deserialize, Serialize};

/// Provider error details may contain payment data and don't leave the client.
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
    pub metadata: ChargeMetadata,
}

#[derive(Debug, Serialize)]
pub struct ChargeMetadata {
    pub warppay_order_id: String,
}

/// Keep polling if the provider introduces a new status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PixStatus {
    Pending,
    Paid,
    Expired,
    Unknown,
}

impl PixStatus {
    pub fn as_str(&self) -> &str {
        match self {
            PixStatus::Pending => "PENDING",
            PixStatus::Paid => "PAID",
            PixStatus::Expired => "EXPIRED",
            PixStatus::Unknown => "UNKNOWN",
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
            _ => PixStatus::Unknown,
        })
    }
}

/// Fields we use from `POST /transparents/create` -> `data`.
#[derive(Debug, Deserialize)]
pub struct CreateData {
    pub id: String,
    pub amount: u64,
    #[serde(rename = "devMode")]
    pub dev_mode: bool,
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

#[derive(Deserialize)]
pub struct ChargeLookup {
    pub id: String,
    pub status: PixStatus,
    pub amount: u64,
    #[serde(rename = "devMode")]
    pub dev_mode: bool,
    #[serde(rename = "externalId")]
    pub external_id: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

impl ChargeLookup {
    pub fn order_id(&self) -> anyhow::Result<&str> {
        let tagged_id = self
            .metadata
            .as_ref()
            .and_then(|value| value.get("warppay_order_id"))
            .and_then(serde_json::Value::as_str);
        match (self.external_id.as_deref(), tagged_id) {
            (Some(external_id), Some(tagged_id)) if external_id != tagged_id => {
                anyhow::bail!("provider returned conflicting charge order ids");
            }
            (Some(id), _) | (_, Some(id)) if !id.is_empty() => Ok(id),
            _ => anyhow::bail!("provider charge did not include an order id"),
        }
    }
}

/// Body for `POST /pix/send`. `externalId` is the provider's idempotency key.
// No `Debug`: it holds the customer's PIX key and must never end up in a log.
#[derive(Serialize)]
pub struct PayoutRequest {
    pub amount: u64,
    #[serde(rename = "externalId")]
    pub external_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub pix: PixDestination,
}

#[derive(Serialize)]
pub struct PixDestination {
    pub key: String,
    #[serde(rename = "type")]
    pub key_type: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayoutStatus {
    Pending,
    Completed,
    Failed,
    Unknown,
}

impl PayoutStatus {
    pub fn as_str(&self) -> &str {
        match self {
            PayoutStatus::Pending => "PENDING",
            PayoutStatus::Completed => "COMPLETE",
            PayoutStatus::Failed => "FAILED",
            PayoutStatus::Unknown => "UNKNOWN",
        }
    }
}

impl<'de> Deserialize<'de> for PayoutStatus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "PENDING" => PayoutStatus::Pending,
            "COMPLETE" => PayoutStatus::Completed,
            "FAILED" | "CANCELLED" | "EXPIRED" | "REFUNDED" => PayoutStatus::Failed,
            _ => PayoutStatus::Unknown,
        })
    }
}

/// Fields used from `POST /pix/send` and `GET /pix/get`.
#[derive(Debug, Deserialize)]
pub struct PayoutData {
    pub id: String,
    pub status: PayoutStatus,
    pub amount: u64,
    #[serde(rename = "platformFee")]
    pub platform_fee: u64,
    #[serde(rename = "devMode")]
    pub dev_mode: bool,
    #[serde(rename = "externalId")]
    pub external_id: String,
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
                "amount": 100,
                "devMode": true,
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
        assert_eq!(check.status, PixStatus::Unknown);
        assert_eq!(check.status.as_str(), "UNKNOWN");
    }

    #[test]
    fn requires_provider_to_echo_the_charge_order_id() {
        let mut charge = ChargeLookup {
            id: "pix_test".into(),
            status: PixStatus::Paid,
            amount: 1000,
            dev_mode: true,
            external_id: None,
            metadata: None,
        };
        assert!(charge.order_id().is_err());
        charge.metadata = Some(serde_json::json!({"warppay_order_id": "test-order"}));
        assert_eq!(charge.order_id().unwrap(), "test-order");
        charge.external_id = Some("different-order".into());
        assert!(charge.order_id().is_err());
        charge.external_id = Some("test-order".into());
        assert_eq!(charge.order_id().unwrap(), "test-order");
    }

    #[test]
    fn sends_destination_and_idempotency_key_in_the_documented_shape() {
        let request = PayoutRequest {
            amount: 10_000,
            external_id: "test-order".into(),
            description: None,
            pix: PixDestination {
                key: "example@example.invalid".into(),
                key_type: "EMAIL",
            },
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({
                "amount": 10_000,
                "externalId": "test-order",
                "pix": {"key": "example@example.invalid", "type": "EMAIL"}
            })
        );
    }

    #[test]
    fn parses_completed_transfer_with_provider_fee() {
        let envelope: ApiEnvelope<PayoutData> = serde_json::from_value(serde_json::json!({
            "success": true,
            "data": {
                "id": "tran_test", "status": "COMPLETE", "amount": 10000,
                "platformFee": 80, "devMode": false, "externalId": "test-order"
            }
        }))
        .unwrap();
        let transfer = envelope.data.unwrap();
        assert_eq!(transfer.status, PayoutStatus::Completed);
        assert_eq!(transfer.platform_fee, 80);
        assert!(!transfer.dev_mode);
    }
}
