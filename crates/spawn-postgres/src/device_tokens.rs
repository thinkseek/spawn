//! Persistent device-bound authentication tokens (`spawn_device_tokens`).
//!
//! Stores only SHA-256 hashes of `sd1.<device_id>.<secret>` credentials plus
//! non-secret device metadata (label, role, User-Agent, last-seen, revocation
//! timestamp). Direct table reads are revoked from restricted logins; verification
//! runs through [`PostgresStore::verify_device_token`] (`spawn_verify_device_token`)
//! and lifecycle mutations run through `spawn_human_device_tokens`.

use std::fmt;

use postgres::error::SqlState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::row::corrupt;

const VERIFY_DEVICE_TOKEN_SQL: &str = "select spawn_verify_device_token($1)";
const HUMAN_DEVICE_TOKENS_SQL: &str = "select spawn_human_device_tokens($1, $2)";

/// Maximum character length permitted for a bound device label.
pub const MAX_DEVICE_LABEL_CHARS: usize = 80;

/// Maximum character length stored for a device User-Agent summary.
pub const MAX_DEVICE_UA_CHARS: usize = 256;

/// Role bound to a persistent device credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceTokenRole {
    /// Full console operator (may message Master Control, manage queues, approve, and manage devices).
    Operator,
    /// Read-only observer scoped to Spawn-managed read views (no Master Control or mutations).
    Viewer,
}

impl DeviceTokenRole {
    /// Wire/SQL representation of this role.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Viewer => "viewer",
        }
    }

    /// Parses a wire/CLI device role string fail-closed.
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

/// Persisted metadata for one bound browser/device credential (never contains `token_hash` or raw secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTokenRecord {
    /// Stable device identifier (`dev_<16 hex>`).
    pub id: String,
    /// Human-friendly device label (`1..=80` chars).
    pub label: String,
    /// Bound authorization role (`operator` or `viewer`).
    pub role: DeviceTokenRole,
    /// Latest sanitized browser/client User-Agent hint, if known.
    pub user_agent: Option<String>,
    /// Unix epoch milliseconds when this device binding was minted.
    pub created_at_ms: i64,
    /// Unix epoch milliseconds when this device credential was last observed active.
    pub last_seen_at_ms: i64,
    /// Unix epoch milliseconds when revoked (`None` means active / persistent).
    pub revoked_at_ms: Option<i64>,
}

/// Validated inputs required by [`PostgresStore::human_create_device_token`].
#[derive(Debug, Clone)]
pub struct CreateDeviceTokenParams<'a> {
    /// Fresh device ID (`dev_<16 lowercase hex>`).
    pub id: &'a str,
    /// User-supplied or inferred label (`1..=80` chars).
    pub label: &'a str,
    /// Bound role (`operator` or `viewer`).
    pub role: DeviceTokenRole,
    /// Lowercase hex SHA-256 hash (`64` chars) of the raw `sd1.` token.
    pub token_hash: &'a str,
    /// Optional raw User-Agent header to sanitize and clamp.
    pub user_agent: Option<&'a str>,
}

/// Domain error returned by device-token lifecycle operations.
#[derive(Debug)]
pub enum DeviceTokenError {
    /// Caller supplied malformed id, label, hash, or role (HTTP 400).
    Invalid(String),
    /// Referenced device record does not exist or is no longer active (HTTP 404).
    NotFound(String),
    /// Device id or token hash collided with an existing record (HTTP 409).
    Conflict(String),
    /// Underlying PostgreSQL store, pool, privilege, or corrupt-row error.
    Store(StoreError),
}

impl DeviceTokenError {
    /// Returns the wrapped [`StoreError`] when this represents a backend failure.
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

/// Validates a device identifier (`dev_<16 lowercase hex>`).
pub fn validate_device_id(id: &str) -> Result<(), String> {
    let valid = id.strip_prefix("dev_").is_some_and(|hex| {
        hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if valid {
        Ok(())
    } else {
        Err("invalid device id (expected dev_<16 lowercase hex chars>)".to_string())
    }
}

/// Validates and trims a human-visible device label (`1..=80` non-control characters).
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

/// Validates a lowercase 64-character SHA-256 hex digest.
pub fn validate_token_hash(hash_hex: &str) -> Result<(), String> {
    let valid = hash_hex.len() == 64
        && hash_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if valid {
        Ok(())
    } else {
        Err("token_hash must be 64 lowercase hexadecimal characters".to_string())
    }
}

/// Strips control characters and clamps optional User-Agent headers cleanly.
pub fn sanitize_user_agent(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let mut clean: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_DEVICE_UA_CHARS).collect();
    clean.clear();
    Some(truncated)
}

fn map_device_db_error(error: &postgres::Error) -> DeviceTokenError {
    if let Some(db) = error.as_db_error() {
        let code = db.code();
        let msg = db.message().to_string();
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
            .query_one(HUMAN_DEVICE_TOKENS_SQL, &[&op, payload])
            .map_err(|err| map_device_db_error(&err))?;
        Ok(row.get(0))
    }

    /// Verifies a SHA-256 token hash via `spawn_verify_device_token` (`spawn_reader` or the schema owner).
    pub fn verify_device_token(
        &self,
        token_hash_hex: &str,
    ) -> Result<Option<DeviceTokenRecord>, StoreError> {
        if validate_token_hash(token_hash_hex).is_err() {
            return Ok(None);
        }
        let row = self
            .lock()
            .query_one(VERIFY_DEVICE_TOKEN_SQL, &[&token_hash_hex])
            .map_err(|err| crate::backend(&err))?;
        let val: Option<Value> = row.get(0);
        match val {
            Some(v) if !v.is_null() => parse_device_record(&v).map(Some),
            _ => Ok(None),
        }
    }

    /// Creates a new active persistent device token record (`spawn_human` or schema owner).
    pub fn human_create_device_token(
        &self,
        params: &CreateDeviceTokenParams<'_>,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        validate_device_id(params.id).map_err(DeviceTokenError::Invalid)?;
        let label = validate_device_label(params.label).map_err(DeviceTokenError::Invalid)?;
        validate_token_hash(params.token_hash).map_err(DeviceTokenError::Invalid)?;
        let ua = sanitize_user_agent(params.user_agent);
        let payload = json!({
            "id": params.id,
            "label": label,
            "role": params.role.as_str(),
            "token_hash": params.token_hash,
            "user_agent": ua,
        });
        let res = self.call_human_device_tokens("create", &payload)?;
        Ok(parse_device_record(&res["device"])?)
    }

    /// Lists bound devices (`include_revoked=false` returns active persistent devices only).
    pub fn human_list_device_tokens(
        &self,
        include_revoked: bool,
    ) -> Result<Vec<DeviceTokenRecord>, DeviceTokenError> {
        let payload = json!({ "include_revoked": include_revoked });
        let res = self.call_human_device_tokens("list", &payload)?;
        serde_json::from_value(res["devices"].clone()).map_err(|err| corrupt(err).into())
    }

    /// Updates User-Agent and `last_seen_at_ms` on an active device record.
    pub fn human_touch_device_token_ua(
        &self,
        id: &str,
        user_agent: Option<&str>,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        validate_device_id(id).map_err(DeviceTokenError::Invalid)?;
        let ua = sanitize_user_agent(user_agent);
        let payload = json!({ "id": id, "user_agent": ua });
        let res = self.call_human_device_tokens("touch_ua", &payload)?;
        Ok(parse_device_record(&res["device"])?)
    }

    /// Renames an active bound device (`1..=80` chars).
    pub fn human_rename_device_token(
        &self,
        id: &str,
        label: &str,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        validate_device_id(id).map_err(DeviceTokenError::Invalid)?;
        let clean_label = validate_device_label(label).map_err(DeviceTokenError::Invalid)?;
        let payload = json!({ "id": id, "label": clean_label });
        let res = self.call_human_device_tokens("rename", &payload)?;
        Ok(parse_device_record(&res["device"])?)
    }

    /// Revokes a bound device immediately (idempotent on already-revoked records).
    pub fn human_revoke_device_token(
        &self,
        id: &str,
    ) -> Result<DeviceTokenRecord, DeviceTokenError> {
        validate_device_id(id).map_err(DeviceTokenError::Invalid)?;
        let payload = json!({ "id": id });
        let res = self.call_human_device_tokens("revoke", &payload)?;
        Ok(parse_device_record(&res["device"])?)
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
        assert!(validate_device_id("dev_0123").is_err());
        assert!(validate_device_id("dev_0123456789abcdeF").is_err());
        assert!(validate_device_id("bad_0123456789abcdef").is_err());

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
        let long_ua = format!("Mozilla/5.0\n{}", "x".repeat(400));
        let cleaned = sanitize_user_agent(Some(&long_ua)).expect("sanitized");
        assert_eq!(cleaned.chars().count(), MAX_DEVICE_UA_CHARS);
        assert!(!cleaned.chars().any(char::is_control));
    }
}
