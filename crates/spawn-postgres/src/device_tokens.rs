//! Persistent device-bound authentication tokens (`spawn_device_tokens`).

use std::fmt;

use postgres::error::SqlState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::row::corrupt;

/// Maximum character length permitted for a bound device label.
pub const MAX_DEVICE_LABEL_CHARS: usize = 80;
/// Maximum character length stored for a device User-Agent summary.
pub const MAX_DEVICE_UA_CHARS: usize = 256;

/// Role bound to a persistent device credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceTokenRole {
    /// Full console operator.
    Operator,
    /// Read-only observer.
    Viewer,
}

impl DeviceTokenRole {
    /// Wire/SQL string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Viewer => "viewer",
        }
    }

    /// Parse a wire/CLI device role string fail-closed.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "operator" => Ok(Self::Operator),
            "viewer" => Ok(Self::Viewer),
            other => Err(format!(
                "invalid device role {other:?}: expected \"operator\" or \"viewer\""
            )),
        }
    }
}

impl fmt::Display for DeviceTokenRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Persisted metadata for one bound browser/device credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTokenRecord {
    /// Stable device identifier (`dev_<16 hex>`).
    pub id: String,
    /// Human-friendly device label (`1..=80` chars).
    pub label: String,
    /// Bound authorization role.
    pub role: DeviceTokenRole,
    /// Latest sanitized User-Agent hint.
    pub user_agent: Option<String>,
    /// Creation timestamp (ms).
    pub created_at_ms: i64,
    /// Last active timestamp (ms).
    pub last_seen_at_ms: i64,
    /// Revocation timestamp (ms), or `None` while active.
    pub revoked_at_ms: Option<i64>,
}

/// Validated inputs required by [`PostgresStore::human_create_device_token`].
#[derive(Debug, Clone)]
pub struct CreateDeviceTokenParams<'a> {
    /// Fresh device ID (`dev_<16 lowercase hex>`).
    pub id: &'a str,
    /// Label (`1..=80` chars).
    pub label: &'a str,
    /// Bound role.
    pub role: DeviceTokenRole,
    /// Lowercase 64-hex SHA-256 hash of the raw token.
    pub token_hash: &'a str,
    /// Optional raw User-Agent header.
    pub user_agent: Option<&'a str>,
}

/// Domain error returned by device-token lifecycle operations.
#[derive(Debug)]
pub enum DeviceTokenError {
    /// Malformed input (HTTP 400).
    Invalid(String),
    /// Device record not found or inactive (HTTP 404).
    NotFound(String),
    /// Device id or token hash conflict (HTTP 409).
    Conflict(String),
    /// Underlying PostgreSQL store error.
    Store(StoreError),
}

impl DeviceTokenError {
    /// Return the wrapped [`StoreError`] for backend failures.
    pub const fn store_error(&self) -> Option<&StoreError> {
        match self {
            Self::Store(err) => Some(err),
            Self::Invalid(_) | Self::NotFound(_) | Self::Conflict(_) => None,
        }
    }
}

impl fmt::Display for DeviceTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(msg) | Self::NotFound(msg) | Self::Conflict(msg) => f.write_str(msg),
            Self::Store(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for DeviceTokenError {}

impl From<StoreError> for DeviceTokenError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validate a device identifier (`dev_<16 lowercase hex>`).
pub fn validate_device_id(id: &str) -> Result<(), String> {
    if id
        .strip_prefix("dev_")
        .is_some_and(|hex| is_lower_hex(hex, 16))
    {
        Ok(())
    } else {
        Err("invalid device id (expected dev_<16 lowercase hex chars>)".to_string())
    }
}

/// Validate and trim a device label (`1..=80` non-control chars).
pub fn validate_device_label(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count == 0 || count > MAX_DEVICE_LABEL_CHARS {
        return Err(format!(
            "device label must be 1..={MAX_DEVICE_LABEL_CHARS} characters"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("device label must not contain control characters".to_string());
    }
    Ok(trimmed.to_string())
}

/// Validate a lowercase 64-character SHA-256 hex digest.
pub fn validate_token_hash(hash_hex: &str) -> Result<(), String> {
    if is_lower_hex(hash_hex, 64) {
        Ok(())
    } else {
        Err("token_hash must be 64 lowercase hexadecimal characters".to_string())
    }
}

/// Strip control characters and clamp an optional User-Agent header.
pub fn sanitize_user_agent(raw: Option<&str>) -> Option<String> {
    let clean: String = raw?
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = clean.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(MAX_DEVICE_UA_CHARS).collect())
}

fn map_device_db_error(error: &postgres::Error) -> DeviceTokenError {
    if let Some(db) = error.as_db_error() {
        let (code, msg) = (db.code(), db.message().to_string());
        if *code == SqlState::INVALID_PARAMETER_VALUE {
            return DeviceTokenError::Invalid(msg);
        }
        if *code == SqlState::NO_DATA_FOUND {
            return DeviceTokenError::NotFound(msg);
        }
        if *code == SqlState::UNIQUE_VIOLATION
            || *code == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE
        {
            return DeviceTokenError::Conflict(msg);
        }
    }
    DeviceTokenError::Store(crate::backend(error))
}

fn parse_device_record(value: &Value) -> Result<DeviceTokenRecord, StoreError> {
    serde_json::from_value(value.clone()).map_err(corrupt)
}

impl PostgresStore {
    fn call_human_device_tokens(
        &self,
        op: &str,
        payload: &Value,
    ) -> Result<Value, DeviceTokenError> {
        let row = self
            .lock()
            .query_one("select spawn_human_device_tokens($1, $2)", &[&op, payload])
            .map_err(|err| map_device_db_error(&err))?;
        Ok(row.get(0))
    }

    fn device_op(&self, op: &str, payload: &Value) -> Result<DeviceTokenRecord, DeviceTokenError> {
        let res = self.call_human_device_tokens(op, payload)?;
        Ok(parse_device_record(&res["device"])?)
    }

    /// Verify a SHA-256 token hash via `spawn_verify_device_token`.
    pub fn verify_device_token(
        &self,
        token_hash_hex: &str,
    ) -> Result<Option<DeviceTokenRecord>, StoreError> {
        if validate_token_hash(token_hash_hex).is_err() {
            return Ok(None);
        }
        let val: Option<Value> = self
            .lock()
            .query_one("select spawn_verify_device_token($1)", &[&token_hash_hex])
            .map_err(|err| crate::backend(&err))?
            .get(0);
        match val {
            Some(v) if !v.is_null() => parse_device_record(&v).map(Some),
            _ => Ok(None),
        }
    }

    /// Create a new active persistent device token record.
    pub fn human_create_device_token(
        &self,
        params: &CreateDeviceTokenParams<'_>,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        validate_device_id(params.id).map_err(DeviceTokenError::Invalid)?;
        let label = validate_device_label(params.label).map_err(DeviceTokenError::Invalid)?;
        validate_token_hash(params.token_hash).map_err(DeviceTokenError::Invalid)?;
        self.device_op(
            "create",
            &json!({
                "id": params.id,
                "label": label,
                "role": params.role.as_str(),
                "token_hash": params.token_hash,
                "user_agent": sanitize_user_agent(params.user_agent),
            }),
        )
    }

    /// List bound devices (`include_revoked=false` returns active devices only).
    pub fn human_list_device_tokens(
        &self,
        include_revoked: bool,
    ) -> Result<Vec<DeviceTokenRecord>, DeviceTokenError> {
        let res =
            self.call_human_device_tokens("list", &json!({ "include_revoked": include_revoked }))?;
        serde_json::from_value(res["devices"].clone()).map_err(|err| corrupt(err).into())
    }

    /// Update User-Agent and `last_seen_at_ms` on an active device record.
    pub fn human_touch_device_token_ua(
        &self,
        id: &str,
        user_agent: Option<&str>,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        validate_device_id(id).map_err(DeviceTokenError::Invalid)?;
        self.device_op(
            "touch_ua",
            &json!({ "id": id, "user_agent": sanitize_user_agent(user_agent) }),
        )
    }

    /// Rename an active bound device (`1..=80` chars).
    pub fn human_rename_device_token(
        &self,
        id: &str,
        label: &str,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        validate_device_id(id).map_err(DeviceTokenError::Invalid)?;
        let clean_label = validate_device_label(label).map_err(DeviceTokenError::Invalid)?;
        self.device_op("rename", &json!({ "id": id, "label": clean_label }))
    }

    /// Revoke a bound device immediately (idempotent on already-revoked records).
    pub fn human_revoke_device_token(
        &self,
        id: &str,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        validate_device_id(id).map_err(DeviceTokenError::Invalid)?;
        self.device_op("revoke", &json!({ "id": id }))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DeviceTokenRole, MAX_DEVICE_LABEL_CHARS, MAX_DEVICE_UA_CHARS, sanitize_user_agent,
        validate_device_id, validate_device_label, validate_token_hash,
    };

    #[test]
    fn validators_enforce_device_id_label_role_hash_and_ua() {
        assert_eq!(
            DeviceTokenRole::parse("operator"),
            Ok(DeviceTokenRole::Operator)
        );
        assert_eq!(
            DeviceTokenRole::parse("VIEWER"),
            Ok(DeviceTokenRole::Viewer)
        );
        assert!(DeviceTokenRole::parse("admin").is_err());
        assert!(validate_device_id("dev_0123456789abcdef").is_ok());
        for bad in ["dev_0123", "dev_0123456789abcdeF", "bad_0123456789abcdef"] {
            assert!(validate_device_id(bad).is_err());
        }
        assert_eq!(
            validate_device_label("  iPad Pro  ").as_deref(),
            Ok("iPad Pro")
        );
        assert!(validate_device_label("   ").is_err());
        assert!(validate_device_label("a\nb").is_err());
        assert!(validate_device_label(&"x".repeat(MAX_DEVICE_LABEL_CHARS)).is_ok());
        assert!(validate_device_label(&"x".repeat(MAX_DEVICE_LABEL_CHARS + 1)).is_err());
        assert!(validate_token_hash(&"a".repeat(64)).is_ok());
        assert!(validate_token_hash(&"A".repeat(64)).is_err());
        assert!(validate_token_hash(&"a".repeat(63)).is_err());
        assert_eq!(sanitize_user_agent(None), None);
        assert_eq!(sanitize_user_agent(Some("   \n\t ")), None);
        let cleaned = sanitize_user_agent(Some(&format!("Mozilla/5.0\n{}", "x".repeat(400))))
            .expect("sanitized");
        assert_eq!(cleaned.chars().count(), MAX_DEVICE_UA_CHARS);
        assert!(!cleaned.chars().any(char::is_control));
    }
}
