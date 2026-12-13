//! Model attestation verification and sanitized provider bill parsing for
//! cost reconciliation (GitHub #733).
//!
//! `attested_model` is populated only from a verified provider receipt,
//! cryptographic signature, or reconciled provider bill; unverified claims or
//! relay rewrites leave it absent (`None` / `NULL`). Bill lines from CSV or
//! JSON API exports are validated and redacted before entering PostgreSQL.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::redact::redact;

/// How an `attested_model` value was verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttestationKind {
    /// A verifiable provider receipt bound to a message id.
    Receipt {},
    /// A cryptographically signed provider attestation payload.
    Signature {},
    /// A reconciled provider bill line naming the message and billed model.
    Bill {},
}

impl AttestationKind {
    /// Wire and SQL representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Receipt {} => "receipt",
            Self::Signature {} => "signature",
            Self::Bill {} => "bill",
        }
    }
}

/// Reversible derived allocation strategy for spreading a reconciled bill
/// across executions in `/api/cost` without mutating `spawn_cost_messages`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "basis", rename_all = "snake_case")]
pub enum AllocationBasis {
    /// Proportional to each execution's price-table estimated USD.
    EstimatedUsd {},
    /// Proportional to each execution's total token count.
    Tokens {},
    /// No allocation (reverts derived per-execution bill allocation to null).
    None {},
}

impl Default for AllocationBasis {
    fn default() -> Self {
        Self::EstimatedUsd {}
    }
}

impl AllocationBasis {
    /// Wire and query-parameter representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EstimatedUsd {} => "estimated_usd",
            Self::Tokens {} => "tokens",
            Self::None {} => "none",
        }
    }

    /// Parse a query parameter or CLI value.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "estimated_usd" => Some(Self::EstimatedUsd {}),
            "tokens" => Some(Self::Tokens {}),
            "none" => Some(Self::None {}),
            _ => None,
        }
    }
}

/// Canonical model identity used for mismatch and attestation comparison,
/// matching `spawn_cost_model_mismatch` in `sql/cost_reconcile.sql`:
///
/// 1. Trim whitespace and lowercase; empty strings map to `None`.
/// 2. Strip trailing effort tiers (`-low`, `-medium`, `-high`, `-xhigh`, `-max`)
///    and 6–8 digit date stamps (`-YYYYMMDD`) in either order.
/// 3. Resolve explicit closed-set request-to-served aliases (such as `agy`'s
///    `gemini-pro-orchestrator-neon` -> `gemini-4-neon`).
///
/// Raw `requested_model`, `model`, and `attested_model` values stay untouched
/// in storage for auditability; canonicalization is used only to decide whether
/// two non-empty model names represent the same underlying model.
#[must_use]
pub fn canonical_model_id(raw: &str) -> Option<String> {
    fn strip_date(s: &str) -> Option<&str> {
        let dash = s.rfind('-')?;
        let stamp = &s[dash + 1..];
        ((6..=8).contains(&stamp.len()) && stamp.bytes().all(|b| b.is_ascii_digit()))
            .then_some(&s[..dash])
    }
    fn strip_effort(s: &str) -> Option<&str> {
        ["-low", "-medium", "-high", "-xhigh", "-max"]
            .into_iter()
            .find_map(|suffix| s.strip_suffix(suffix))
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    let mut cur = lowered.as_str();
    while let Some(next) = strip_effort(cur).or_else(|| strip_date(cur)) {
        cur = next;
    }
    if cur.is_empty() {
        return None;
    }
    let canonical = match cur {
        "gemini-pro-orchestrator-neon" => "gemini-4-neon",
        "gemini-pro-orchestrator" => "gemini-4-carbon",
        "gemini-pro-orchestrator-argon" => "gemini-4-argon",
        other => other,
    };
    Some(canonical.to_string())
}

/// True when any two non-empty model names among `requested`, `reported`, and
/// `attested` disagree after [`canonical_model_id`] normalization.
#[must_use]
pub fn models_conflict(
    requested: Option<&str>,
    reported: Option<&str>,
    attested: Option<&str>,
) -> bool {
    let req = requested.and_then(canonical_model_id);
    let rep = reported.and_then(canonical_model_id);
    let att = attested.and_then(canonical_model_id);
    matches!((&req, &rep), (Some(a), Some(b)) if a != b)
        || matches!((&req, &att), (Some(a), Some(b)) if a != b)
        || matches!((&rep, &att), (Some(a), Some(b)) if a != b)
}

/// Errors returned by attestation verification or bill import parsing.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReconcileError {
    /// Missing or invalid field in an attestation or bill input.
    #[error("{0}")]
    Invalid(String),
    /// Provider receipt or signature failed cryptographic verification.
    #[error("attestation verification failed: {0}")]
    VerificationFailed(String),
}

/// A signed provider receipt/signature claim submitted for verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedProviderReceipt {
    /// Usage source namespace (`claude`, `usage`, etc.) in `spawn_cost_messages`.
    pub usage_source: String,
    /// Upstream message identifier within `usage_source`.
    pub message_id: String,
    /// Model identifier attested by the provider.
    pub attested_model: String,
    /// Provider receipt or signature reference identifier.
    pub provider_receipt_id: String,
    /// Issuance timestamp in Unix epoch milliseconds.
    pub issued_at_ms: i64,
    /// Verification kind (`receipt` or `signature`).
    pub kind: AttestationKind,
    /// Hex-encoded HMAC-SHA256 signature over the canonical attestation fields.
    pub signature_hex: String,
}

/// Proof-carrying token produced exclusively by [`verify_provider_receipt`].
///
/// Only a `VerifiedAttestation` can write `spawn_cost_messages.attested_model`
/// through `PostgresStore::cost_attest_verified`, guaranteeing unverified or
/// missing provider proofs stay `NULL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAttestation {
    usage_source: String,
    message_id: String,
    attested_model: String,
    kind: AttestationKind,
    attestation_ref: String,
}

impl VerifiedAttestation {
    /// Usage source namespace in `spawn_cost_messages`.
    pub fn usage_source(&self) -> &str {
        &self.usage_source
    }

    /// Message identifier in `spawn_cost_messages`.
    pub fn message_id(&self) -> &str {
        &self.message_id
    }

    /// Provider-attested model identifier.
    pub fn attested_model(&self) -> &str {
        &self.attested_model
    }

    /// Attestation kind (`receipt` or `signature`).
    pub fn kind(&self) -> AttestationKind {
        self.kind
    }

    /// Provider receipt or signature reference string.
    pub fn attestation_ref(&self) -> &str {
        &self.attestation_ref
    }
}

/// Compute the canonical HMAC-SHA256 hex digest for a provider receipt (test helper).
#[cfg(any(test, feature = "testing"))]
pub fn sign_provider_receipt(receipt: &SignedProviderReceipt, secret_key: &[u8]) -> String {
    let payload = canonical_receipt_bytes(receipt);
    hex_lower(&hmac_sha256(secret_key, &payload))
}

/// Verify a signed provider receipt against a trusted key.
///
/// Rejects missing keys, blank fields, `AttestationKind::Bill {}` (which must
/// come from `spawn_cost_bill_import`), and invalid or tampered signatures.
pub fn verify_provider_receipt(
    receipt: &SignedProviderReceipt,
    secret_key: &[u8],
) -> Result<VerifiedAttestation, ReconcileError> {
    if secret_key.is_empty() {
        return Err(ReconcileError::VerificationFailed(
            "trusted verification key is empty".into(),
        ));
    }
    if matches!(receipt.kind, AttestationKind::Bill {}) {
        return Err(ReconcileError::VerificationFailed(
            "bill attestations must be imported via bill reconciliation".into(),
        ));
    }
    let usage_source = non_blank(&receipt.usage_source, "usage_source")?;
    let message_id = non_blank(&receipt.message_id, "message_id")?;
    let attested_model = non_blank(&receipt.attested_model, "attested_model")?;
    let receipt_id = non_blank(&receipt.provider_receipt_id, "provider_receipt_id")?;
    let provided = decode_hex_32(&receipt.signature_hex)
        .ok_or_else(|| ReconcileError::VerificationFailed("malformed signature hex".into()))?;
    let expected = hmac_sha256(secret_key, &canonical_receipt_bytes(receipt));
    if !constant_time_eq(&provided, &expected) {
        return Err(ReconcileError::VerificationFailed(
            "signature mismatch".into(),
        ));
    }
    Ok(VerifiedAttestation {
        usage_source: usage_source.to_string(),
        message_id: message_id.to_string(),
        attested_model: attested_model.to_string(),
        kind: receipt.kind,
        attestation_ref: redact(receipt_id),
    })
}

fn canonical_receipt_bytes(receipt: &SignedProviderReceipt) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128);
    for field in [
        "spawn-cost-attest-v1",
        receipt.kind.as_str(),
        receipt.usage_source.as_str(),
        receipt.message_id.as_str(),
        receipt.attested_model.as_str(),
        receipt.provider_receipt_id.as_str(),
        &receipt.issued_at_ms.to_string(),
    ] {
        buf.extend_from_slice(&(field.len() as u64).to_be_bytes());
        buf.extend_from_slice(field.as_bytes());
    }
    buf
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.trim().as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[idx] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(any(test, feature = "testing"))]
fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// One sanitized provider bill line ready for idempotent import into
/// `spawn_cost_bills`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillLine {
    /// Billing source identifier (for example `anthropic-api`, `openai-csv`).
    pub source: String,
    /// Provider invoice or statement document identifier.
    pub document_id: String,
    /// Line key within `(source, document_id)` for idempotent deduplication.
    #[serde(default = "default_line_key")]
    pub line_key: String,
    /// ISO-4217 uppercase 3-letter currency code (`USD`, `EUR`, `CNY`, ...).
    pub currency: String,
    /// Exact decimal amount billed in `currency` (stored as PostgreSQL `numeric`).
    pub amount: String,
    /// Optional FX rate to USD (positive decimal string; omitted when missing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx_rate_to_usd: Option<String>,
    /// Inclusive billing period start in Unix epoch milliseconds.
    pub period_start_ms: i64,
    /// Exclusive billing period end in Unix epoch milliseconds.
    pub period_end_ms: i64,
    /// Ingestion timestamp in Unix epoch milliseconds.
    pub ingested_at_ms: i64,
    /// Optional provider-attested model identifier on this bill line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional `spawn_cost_messages.usage_source` matched by this bill line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_source: Option<String>,
    /// Optional `spawn_cost_messages.message_id` matched by this bill line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Optional execution identifier matched by this bill line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    /// Optional redacted account or pool label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

fn default_line_key() -> String {
    "_total".to_string()
}

/// Parse and validate sanitized bill lines from a provider CSV export.
///
/// Required columns: `source`, `document_id`, `currency`, `period_start_ms`,
/// `period_end_ms`, `amount`. Optional columns: `line_key`, `ingested_at_ms`,
/// `fx_rate_to_usd`, `model`, `usage_source`, `message_id`, `execution_id`,
/// `account`.
pub fn parse_bill_csv(
    csv: &str,
    default_ingested_at_ms: i64,
) -> Result<Vec<BillLine>, ReconcileError> {
    let rows = parse_csv_rows(csv)?;
    let Some((header, data_rows)) = rows.split_first() else {
        return Err(ReconcileError::Invalid("bill CSV is empty".into()));
    };
    let mut cols: BTreeMap<&str, usize> = BTreeMap::new();
    for (idx, name) in header.iter().enumerate() {
        let key = name.trim().trim_start_matches('\u{feff}');
        if !key.is_empty() {
            cols.insert(key, idx);
        }
    }
    for required in [
        "source",
        "document_id",
        "currency",
        "period_start_ms",
        "period_end_ms",
        "amount",
    ] {
        if !cols.contains_key(required) {
            return Err(ReconcileError::Invalid(format!(
                "bill CSV missing required column '{required}'"
            )));
        }
    }

    let mut out = Vec::new();
    for (row_idx, fields) in data_rows.iter().enumerate() {
        if fields.iter().all(|cell| cell.trim().is_empty()) {
            continue;
        }
        let line_no = row_idx + 2;
        let get = |name: &str| -> Option<&str> {
            cols.get(name)
                .and_then(|&i| fields.get(i))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        };
        let req = |name: &str| -> Result<&str, ReconcileError> {
            get(name).ok_or_else(|| {
                ReconcileError::Invalid(format!("bill CSV line {line_no}: missing '{name}'"))
            })
        };
        let period_start_ms = parse_i64(req("period_start_ms")?, "period_start_ms", line_no)?;
        let period_end_ms = parse_i64(req("period_end_ms")?, "period_end_ms", line_no)?;
        let ingested_at_ms = match get("ingested_at_ms") {
            Some(v) => parse_i64(v, "ingested_at_ms", line_no)?,
            None => default_ingested_at_ms,
        };
        let raw_line = BillLine {
            source: req("source")?.to_string(),
            document_id: req("document_id")?.to_string(),
            line_key: get("line_key")
                .map_or_else(|| format!("line-{line_no}"), ToString::to_string),
            currency: req("currency")?.to_string(),
            amount: req("amount")?.to_string(),
            fx_rate_to_usd: get("fx_rate_to_usd").map(ToString::to_string),
            period_start_ms,
            period_end_ms,
            ingested_at_ms,
            model: get("model").map(ToString::to_string),
            usage_source: get("usage_source").map(ToString::to_string),
            message_id: get("message_id").map(ToString::to_string),
            execution_id: get("execution_id").map(ToString::to_string),
            account: get("account").map(ToString::to_string),
        };
        out.push(sanitize_bill_line(raw_line)?);
    }
    if out.is_empty() {
        return Err(ReconcileError::Invalid(
            "bill CSV contains no data rows".into(),
        ));
    }
    Ok(out)
}

/// Parse and validate sanitized bill lines from a provider JSON API payload.
///
/// Accepts either a JSON array of [`BillLine`] objects or a single document
/// object `{source, document_id, currency, period_start_ms, period_end_ms,
/// ingested_at_ms?, fx_rate_to_usd?, lines: [...]}`.
pub fn parse_bill_json(
    raw: &str,
    default_ingested_at_ms: i64,
) -> Result<Vec<BillLine>, ReconcileError> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| ReconcileError::Invalid(format!("invalid bill JSON: {e}")))?;
    match value {
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                return Err(ReconcileError::Invalid("bill JSON array is empty".into()));
            }
            items
                .into_iter()
                .map(|mut item| {
                    if let serde_json::Value::Object(ref mut obj) = item {
                        if !obj.contains_key("ingested_at_ms") {
                            obj.insert(
                                "ingested_at_ms".into(),
                                serde_json::json!(default_ingested_at_ms),
                            );
                        }
                        stringify_numeric(obj, "amount");
                        stringify_numeric(obj, "fx_rate_to_usd");
                    }
                    let line: BillLine = serde_json::from_value(item)
                        .map_err(|e| ReconcileError::Invalid(format!("invalid bill line: {e}")))?;
                    sanitize_bill_line(line)
                })
                .collect()
        }
        serde_json::Value::Object(doc) => parse_bill_document_object(&doc, default_ingested_at_ms),
        _ => Err(ReconcileError::Invalid(
            "bill JSON must be an object or array of bill lines".into(),
        )),
    }
}

fn parse_bill_document_object(
    doc: &serde_json::Map<String, serde_json::Value>,
    default_ingested_at_ms: i64,
) -> Result<Vec<BillLine>, ReconcileError> {
    let base = BillDocDefaults {
        source: doc_str(doc, "source")?,
        document_id: doc_str(doc, "document_id")?,
        currency: doc_str(doc, "currency")?,
        period_start_ms: doc_i64(doc, "period_start_ms")?,
        period_end_ms: doc_i64(doc, "period_end_ms")?,
        ingested_at_ms: doc
            .get("ingested_at_ms")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(default_ingested_at_ms),
        fx_rate_to_usd: doc_decimal(doc, "fx_rate_to_usd"),
        account: opt_str(doc, "account"),
    };
    let Some(lines_val) = doc.get("lines") else {
        return Ok(vec![bill_line_from_obj(doc, &base, default_line_key())?]);
    };
    let arr = lines_val
        .as_array()
        .ok_or_else(|| ReconcileError::Invalid("bill document 'lines' must be an array".into()))?;
    if arr.is_empty() {
        return Err(ReconcileError::Invalid(
            "bill document 'lines' is empty".into(),
        ));
    }
    arr.iter()
        .enumerate()
        .map(|(idx, entry)| {
            let obj = entry.as_object().ok_or_else(|| {
                ReconcileError::Invalid(format!("bill line {idx} must be a JSON object"))
            })?;
            bill_line_from_obj(obj, &base, format!("line-{}", idx + 1))
        })
        .collect()
}

struct BillDocDefaults {
    source: String,
    document_id: String,
    currency: String,
    period_start_ms: i64,
    period_end_ms: i64,
    ingested_at_ms: i64,
    fx_rate_to_usd: Option<String>,
    account: Option<String>,
}

fn bill_line_from_obj(
    obj: &serde_json::Map<String, serde_json::Value>,
    base: &BillDocDefaults,
    fallback_key: String,
) -> Result<BillLine, ReconcileError> {
    let amount = doc_decimal(obj, "amount")
        .ok_or_else(|| ReconcileError::Invalid("bill line missing 'amount'".into()))?;
    sanitize_bill_line(BillLine {
        source: base.source.clone(),
        document_id: base.document_id.clone(),
        line_key: opt_str(obj, "line_key").unwrap_or(fallback_key),
        currency: opt_str(obj, "currency").unwrap_or_else(|| base.currency.clone()),
        amount,
        fx_rate_to_usd: doc_decimal(obj, "fx_rate_to_usd").or_else(|| base.fx_rate_to_usd.clone()),
        period_start_ms: obj
            .get("period_start_ms")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(base.period_start_ms),
        period_end_ms: obj
            .get("period_end_ms")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(base.period_end_ms),
        ingested_at_ms: obj
            .get("ingested_at_ms")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(base.ingested_at_ms),
        model: opt_str(obj, "model"),
        usage_source: opt_str(obj, "usage_source"),
        message_id: opt_str(obj, "message_id"),
        execution_id: opt_str(obj, "execution_id"),
        account: opt_str(obj, "account").or_else(|| base.account.clone()),
    })
}

fn opt_str(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string)
}

/// Validate and redact a [`BillLine`] before storing it in PostgreSQL.
pub fn sanitize_bill_line(mut line: BillLine) -> Result<BillLine, ReconcileError> {
    line.source = redact(non_blank(&line.source, "source")?);
    line.document_id = redact(non_blank(&line.document_id, "document_id")?);
    line.line_key = redact(non_blank(&line.line_key, "line_key")?);
    line.currency = non_blank(&line.currency, "currency")?.to_ascii_uppercase();
    if line.currency.len() != 3 || !line.currency.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(ReconcileError::Invalid(format!(
            "currency must be a 3-letter ISO-4217 code, got '{}'",
            line.currency
        )));
    }
    validate_decimal(&line.amount, "amount", false)?;
    if let Some(ref fx) = line.fx_rate_to_usd {
        validate_decimal(fx, "fx_rate_to_usd", true)?;
    }
    if line.period_end_ms <= line.period_start_ms {
        return Err(ReconcileError::Invalid(
            "period_end_ms must be greater than period_start_ms".into(),
        ));
    }
    line.model = line.model.and_then(|v| non_empty_redacted(&v));
    line.usage_source = line.usage_source.and_then(|v| non_empty_redacted(&v));
    line.message_id = line.message_id.and_then(|v| non_empty_redacted(&v));
    line.execution_id = line.execution_id.and_then(|v| non_empty_redacted(&v));
    line.account = line.account.and_then(|v| non_empty_redacted(&v));
    Ok(line)
}

fn non_empty_redacted(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| redact(trimmed))
}

fn non_blank<'a>(text: &'a str, name: &str) -> Result<&'a str, ReconcileError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ReconcileError::Invalid(format!("{name} must not be blank")));
    }
    Ok(trimmed)
}

fn parse_i64(text: &str, name: &str, line_no: usize) -> Result<i64, ReconcileError> {
    text.parse::<i64>().map_err(|_| {
        ReconcileError::Invalid(format!(
            "bill CSV line {line_no}: invalid integer for '{name}': '{text}'"
        ))
    })
}

fn validate_decimal(text: &str, name: &str, strictly_positive: bool) -> Result<(), ReconcileError> {
    let trimmed = text.trim();
    let parsed: f64 = trimmed.parse().map_err(|_| {
        ReconcileError::Invalid(format!("invalid decimal for '{name}': '{trimmed}'"))
    })?;
    if !parsed.is_finite() {
        return Err(ReconcileError::Invalid(format!(
            "non-finite decimal for '{name}': '{trimmed}'"
        )));
    }
    if strictly_positive && parsed <= 0.0 {
        return Err(ReconcileError::Invalid(format!(
            "'{name}' must be strictly positive, got '{trimmed}'"
        )));
    }
    Ok(())
}

fn stringify_numeric(obj: &mut serde_json::Map<String, serde_json::Value>, key: &str) {
    if let Some(val) = obj.get(key)
        && val.is_number()
    {
        obj.insert(key.to_string(), serde_json::Value::String(val.to_string()));
    }
}

fn doc_str(
    doc: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<String, ReconcileError> {
    doc.get(key)
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| ReconcileError::Invalid(format!("bill JSON missing string '{key}'")))
}

fn doc_i64(
    doc: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<i64, ReconcileError> {
    doc.get(key)
        .and_then(serde_json::Value::as_i64)
        .ok_or_else(|| ReconcileError::Invalid(format!("bill JSON missing integer '{key}'")))
}

fn doc_decimal(doc: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    doc.get(key).and_then(|v| match v {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

/// Minimal RFC-4180 CSV parser handling quoted fields and escaped quotes (`""`).
fn parse_csv_rows(input: &str) -> Result<Vec<Vec<String>>, ReconcileError> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cell.push(ch);
            }
            continue;
        }
        match ch {
            '"' if cell.is_empty() => in_quotes = true,
            ',' => {
                row.push(std::mem::take(&mut cell));
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            '\n' => {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            other => cell.push(other),
        }
    }
    if in_quotes {
        return Err(ReconcileError::Invalid(
            "bill CSV has an unterminated quoted field".into(),
        ));
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_receipt_verification_requires_valid_signature() {
        let key = b"provider-signing-key-v1";
        let mut receipt = SignedProviderReceipt {
            usage_source: "claude".into(),
            message_id: "msg-attest-1".into(),
            attested_model: "claude-opus-5-5".into(),
            provider_receipt_id: "rcpt_01".into(),
            issued_at_ms: 1_765_000_000_000,
            kind: AttestationKind::Signature {},
            signature_hex: String::new(),
        };
        receipt.signature_hex = sign_provider_receipt(&receipt, key);
        let verified = verify_provider_receipt(&receipt, key).expect("valid signature");
        assert_eq!(verified.attested_model(), "claude-opus-5-5");
        assert_eq!(verified.kind(), AttestationKind::Signature {});

        // Tampered model fails verification.
        let mut tampered = receipt.clone();
        tampered.attested_model = "claude-sonnet-4-5".into();
        assert!(verify_provider_receipt(&tampered, key).is_err());

        // Wrong key and missing signature fail verification.
        assert!(verify_provider_receipt(&receipt, b"wrong-key").is_err());
        let mut unsigned = receipt;
        unsigned.signature_hex.clear();
        assert!(verify_provider_receipt(&unsigned, key).is_err());
    }

    #[test]
    fn bill_csv_and_json_parse_validate_and_redact_secrets() {
        let csv = concat!(
            "source,document_id,line_key,currency,amount,fx_rate_to_usd,period_start_ms,period_end_ms,model,message_id,account\n",
            "anthropic-csv,inv-2026-12,l1,usd,12.50,,1000,2000,claude-opus-5-5,msg_1,sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n",
            "openai-csv,inv-2026-12-eur,l2,eur,10.00,1.10,1000,2000,gpt-5.4,,keep:deadbeef01234567\n"
        );
        let lines = parse_bill_csv(csv, 9999).expect("valid CSV");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].currency, "USD");
        assert_eq!(lines[0].ingested_at_ms, 9999);
        assert!(
            !lines[0]
                .account
                .as_deref()
                .unwrap_or("")
                .contains("sk-ant-api03"),
            "plaintext secret in account column must be redacted: {:?}",
            lines[0].account
        );
        assert_eq!(lines[1].fx_rate_to_usd.as_deref(), Some("1.10"));

        let json_doc = r#"{
            "source": "anthropic-api",
            "document_id": "doc-1",
            "currency": "cny",
            "period_start_ms": 1000,
            "period_end_ms": 2000,
            "lines": [{"line_key": "l1", "amount": 72.5, "model": "claude-opus-5-5"}]
        }"#;
        let json_lines = parse_bill_json(json_doc, 5555).expect("valid JSON");
        assert_eq!(json_lines.len(), 1);
        assert_eq!(json_lines[0].currency, "CNY");
        assert_eq!(json_lines[0].amount, "72.5");
        assert_eq!(json_lines[0].fx_rate_to_usd, None);
    }

    #[test]
    fn canonical_model_id_resolves_agy_aliases_and_effort_suffixes() {
        assert_eq!(
            canonical_model_id("gemini-pro-orchestrator-neon").as_deref(),
            Some("gemini-4-neon")
        );
        assert_eq!(
            canonical_model_id("gemini-4-neon-high").as_deref(),
            Some("gemini-4-neon")
        );
        assert_eq!(
            canonical_model_id("gemini-4-neon-xhigh").as_deref(),
            Some("gemini-4-neon")
        );
        assert_eq!(
            canonical_model_id("claude-opus-5-5-20261128-high").as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            canonical_model_id("claude-opus-5-5-high-20261128").as_deref(),
            Some("claude-opus-5-5")
        );
        assert!(!models_conflict(
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-neon-high"),
            Some("gemini-4-neon")
        ));
        assert!(models_conflict(
            Some("gemini-pro-orchestrator-neon"),
            Some("gemini-4-hydrogen-high"),
            None
        ));
        assert!(models_conflict(
            Some("claude-opus-5-5"),
            Some("claude-sonnet-4-5"),
            None
        ));
        assert_eq!(canonical_model_id("   "), None);
        assert_eq!(canonical_model_id("\t\n\r "), None);
        assert_eq!(canonical_model_id("-high"), None);
        assert_eq!(canonical_model_id("-20261128"), None);
        assert_eq!(canonical_model_id("-high-20261128"), None);
        assert_eq!(canonical_model_id("-20261128-high"), None);
        assert!(!models_conflict(Some("\t"), Some("gemini-4-neon"), None));
        assert!(!models_conflict(Some("-high"), Some("gemini-4-neon"), None));
    }
}
