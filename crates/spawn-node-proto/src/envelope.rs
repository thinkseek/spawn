//! Request envelope: routing, `Spawn-Node-*` headers, signing input, and structural checks.

use crate::codec::{is_lower_hex, parse_decimal, sha256_hex};
use crate::keys::{PublicKey, SigningKey, decode_signature};
use crate::{Error, Limit, cas_sync, json, raw_archive, result};
use spawn_cas::Digest;

/// First line of the request signing input.
pub const REQUEST_PREFIX: &str = "spawn-node-req-v1";
pub use spawn_core::node_proto::target::{
    MAX_PATH_TAIL, MAX_QUERY, PATH_PREFIX, check_target, is_job_id, strip_public_prefix,
};
/// Largest allowed `|ts_ms - server_time_ms|` (`409 clock_skew`).
pub const MAX_SKEW_MS: u64 = 120_000;

/// Header carrying the 64-char hex SHA-256 of the node public key.
pub const HEADER_NODE_ID: &str = "Spawn-Node-Id";
/// Header carrying the 32-char lowercase hex boot identifier.
pub const HEADER_BOOT: &str = "Spawn-Node-Boot";
/// Header carrying the strictly increasing per-boot sequence number.
pub const HEADER_SEQ: &str = "Spawn-Node-Seq";
/// Header carrying the node request timestamp in Unix milliseconds.
pub const HEADER_TS: &str = "Spawn-Node-Ts";
/// Header carrying the base64url-encoded 64-byte Ed25519 signature.
pub const HEADER_SIG: &str = "Spawn-Node-Sig";
/// The five request headers in canonical order.
pub const REQUEST_HEADERS: [&str; 5] = [
    HEADER_NODE_ID,
    HEADER_BOOT,
    HEADER_SEQ,
    HEADER_TS,
    HEADER_SIG,
];

/// The three HTTP methods supported by v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// HTTP `GET`.
    Get,
    /// HTTP `POST`.
    Post,
    /// HTTP `PUT`.
    Put,
}

impl Method {
    /// Parse exact uppercase `GET`, `POST`, or `PUT`.
    pub fn parse(text: &str) -> Result<Self, Error> {
        match text {
            "GET" => Ok(Self::Get),
            "POST" => Ok(Self::Post),
            "PUT" => Ok(Self::Put),
            _ => Err(Error::Method),
        }
    }

    /// Uppercase HTTP method name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
        }
    }
}

/// Routed protocol verb derived from `(method, target)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verb {
    /// `POST /node/v1/enroll`, seq 0.
    Enroll,
    /// `POST /node/v1/heartbeat`.
    Heartbeat,
    /// `POST /node/v1/spec`.
    Spec,
    /// `POST /node/v1/agent-events`.
    AgentEvents,
    /// `POST /node/v1/usage`.
    UsageBuckets,
    /// `GET /node/v1/terminal-bridge`.
    TerminalBridge,
    /// `GET /node/v1/artifacts/<algo:hex>`.
    Artifact(Digest),
    /// `GET /node/v1/registry-manifest`.
    RegistryManifest,
    /// `POST /node/v1/jobs/<job_id>/result`.
    Result {
        /// Job identifier.
        job_id: String,
    },
    /// `POST /node/v1/cas/have`.
    CasHave,
    /// `POST /node/v1/cas/batch-get`.
    CasBatchGet,
    /// `PUT /node/v1/cas/batch-put?job_id=...&lease_epoch=...`.
    CasBatchPut {
        /// Lease-binding query parameters.
        query: cas_sync::CasObjectQuery,
    },
    /// `GET /node/v1/cas/objects/<sha256:64hex>?job_id=...&lease_epoch=...`.
    CasObjectGet {
        /// Requested object digest.
        digest: Digest,
        /// Lease-binding query parameters.
        query: cas_sync::CasObjectQuery,
    },
    /// `PUT /node/v1/cas/objects/<sha256:64hex>?job_id=...&lease_epoch=...&kind=...`.
    CasObjectPut {
        /// Uploaded object digest.
        digest: Digest,
        /// Lease-binding and kind query parameters.
        query: cas_sync::CasObjectQuery,
    },
    /// `POST /node/v1/jobs/<job_id>/checkpoint`.
    Checkpoint {
        /// Job identifier.
        job_id: String,
    },
    /// `POST /node/v1/raw-sessions/segments`.
    RawSessionSegment,
}

impl Verb {
    /// Route a validated `(method, target)` pair.
    pub fn route(method: Method, target: &str) -> Result<Self, Error> {
        check_target(target)?;
        let (path, raw_query) = target
            .split_once('?')
            .map_or((target, None), |(p, q)| (p, Some(q)));
        let verb = match &path[PATH_PREFIX.len()..] {
            "enroll" => Self::Enroll,
            "heartbeat" => Self::Heartbeat,
            "spec" => Self::Spec,
            "agent-events" => Self::AgentEvents,
            "usage" => Self::UsageBuckets,
            "terminal-bridge" if raw_query.is_none() => Self::TerminalBridge,
            "registry-manifest" => Self::RegistryManifest,
            "cas/have" => Self::CasHave,
            "cas/batch-get" => Self::CasBatchGet,
            "cas/batch-put" => Self::CasBatchPut {
                query: cas_sync::CasObjectQuery::parse_get(raw_query)?,
            },
            "raw-sessions/segments" if raw_query.is_none() => Self::RawSessionSegment,
            "terminal-bridge" | "raw-sessions/segments" => return Err(Error::Target),
            tail => Self::route_dynamic(method, tail, raw_query)?,
        };
        (verb.method() == method)
            .then_some(verb)
            .ok_or(Error::Method)
    }

    fn route_dynamic(method: Method, tail: &str, raw_query: Option<&str>) -> Result<Self, Error> {
        if let Some(digest) = tail.strip_prefix("artifacts/") {
            return Ok(Self::Artifact(
                Digest::parse(digest).map_err(|_| Error::Target)?,
            ));
        }
        if let Some(digest_str) = tail.strip_prefix("cas/objects/") {
            cas_sync::check_sha256_digest(digest_str).map_err(|_| Error::Target)?;
            let digest = Digest::parse(digest_str).map_err(|_| Error::Target)?;
            return match method {
                Method::Get => Ok(Self::CasObjectGet {
                    digest,
                    query: cas_sync::CasObjectQuery::parse_get(raw_query)?,
                }),
                Method::Put => Ok(Self::CasObjectPut {
                    digest,
                    query: cas_sync::CasObjectQuery::parse(raw_query, true)?,
                }),
                Method::Post => Err(Error::Method),
            };
        }
        if let Some(rest) = tail.strip_prefix("jobs/") {
            if let Some(id) = rest.strip_suffix("/result").filter(|id| is_job_id(id)) {
                return Ok(Self::Result { job_id: id.into() });
            }
            if let Some(id) = rest.strip_suffix("/checkpoint").filter(|id| is_job_id(id)) {
                return Ok(Self::Checkpoint { job_id: id.into() });
            }
        }
        Err(Error::Target)
    }

    /// Required HTTP method for this verb.
    pub fn method(&self) -> Method {
        match self {
            Self::Artifact(_)
            | Self::RegistryManifest
            | Self::TerminalBridge
            | Self::CasObjectGet { .. } => Method::Get,
            Self::CasObjectPut { .. } | Self::CasBatchPut { .. } => Method::Put,
            _ => Method::Post,
        }
    }

    fn single_body_limit(&self) -> Limit {
        match self {
            Self::Enroll => Limit::Enroll,
            Self::Heartbeat => Limit::Beat,
            Self::Spec => Limit::Spec,
            Self::AgentEvents | Self::UsageBuckets => Limit::AgentEvents,
            Self::CasHave => Limit::CasHave,
            Self::CasBatchGet => Limit::CasBatchGet,
            Self::CasBatchPut { .. } => Limit::CasBatch,
            Self::CasObjectPut { .. } => Limit::CasObject,
            Self::Checkpoint { .. } => Limit::Checkpoint,
            _ => Limit::GetBody,
        }
    }

    /// Largest body this verb may carry.
    pub fn body_cap(&self) -> usize {
        match self {
            Self::Result { .. } => {
                Limit::ResultMeta.bytes()
                    + 1
                    + Limit::ResultLog.bytes()
                    + Limit::ResultBundle.bytes()
            }
            Self::RawSessionSegment => {
                Limit::RawSessionMeta.bytes() + 1 + Limit::RawSessionCiphertext.bytes()
            }
            Self::Artifact(_)
            | Self::RegistryManifest
            | Self::TerminalBridge
            | Self::CasObjectGet { .. } => 0,
            other => other.single_body_limit().bytes(),
        }
    }
}

/// Parsed five-header authentication envelope of one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// 64 lowercase hex: SHA-256 of the node's raw public key.
    pub node_id: String,
    /// 32 lowercase hex boot identifier.
    pub boot_id: String,
    /// Strictly increasing per-boot sequence number (`0` only for enroll).
    pub seq: u64,
    /// Unix ms timestamp (node clock plus learned offset).
    pub ts_ms: u64,
    /// Raw 64-byte Ed25519 signature.
    pub sig: Vec<u8>,
}

impl Envelope {
    /// Parse and structurally validate the five `Spawn-Node-*` headers.
    pub fn from_headers<'h>(header: impl Fn(&str) -> Option<&'h str>) -> Result<Self, Error> {
        let get = |name: &'static str| header(name).ok_or(Error::MissingHeader(name));
        let node_id = get(HEADER_NODE_ID)?;
        let boot_id = get(HEADER_BOOT)?;
        if !is_lower_hex(node_id, 64) {
            return Err(Error::Header(HEADER_NODE_ID));
        }
        if !is_lower_hex(boot_id, 32) {
            return Err(Error::Header(HEADER_BOOT));
        }
        let seq = parse_decimal(get(HEADER_SEQ)?).map_err(|_| Error::Header(HEADER_SEQ))?;
        let ts_ms = parse_decimal(get(HEADER_TS)?).map_err(|_| Error::Header(HEADER_TS))?;
        let sig = decode_signature(get(HEADER_SIG)?)?;
        Ok(Self {
            node_id: node_id.to_string(),
            boot_id: boot_id.to_string(),
            seq,
            ts_ms,
            sig,
        })
    }

    /// Format headers in [`REQUEST_HEADERS`] order.
    pub fn to_headers(&self) -> [(&'static str, String); 5] {
        [
            (HEADER_NODE_ID, self.node_id.clone()),
            (HEADER_BOOT, self.boot_id.clone()),
            (HEADER_SEQ, self.seq.to_string()),
            (HEADER_TS, self.ts_ms.to_string()),
            (HEADER_SIG, crate::codec::b64u(&self.sig)),
        ]
    }

    /// Eight-line signing input over `signed_body`.
    pub fn signing_input(&self, method: Method, target: &str, signed_body: &[u8]) -> Vec<u8> {
        request_signing_input(
            method,
            target,
            &self.node_id,
            &self.boot_id,
            self.seq,
            self.ts_ms,
            signed_body,
        )
    }

    /// Verify signature against `key` (whose key id must match `self.node_id`).
    pub fn verify(
        &self,
        key: &PublicKey,
        method: Method,
        target: &str,
        signed_body: &[u8],
    ) -> Result<(), Error> {
        if key.key_id() != self.node_id {
            return Err(Error::Signature);
        }
        key.verify(&self.signing_input(method, target, signed_body), &self.sig)
    }
}

/// Eight ASCII lines signed by a node request, each terminated by `\n`.
pub fn request_signing_input(
    method: Method,
    target: &str,
    node_id: &str,
    boot_id: &str,
    seq: u64,
    ts_ms: u64,
    signed_body: &[u8],
) -> Vec<u8> {
    format!(
        "{REQUEST_PREFIX}\n{}\n{target}\n{node_id}\n{boot_id}\n{seq}\n{ts_ms}\n{}\n",
        method.as_str(),
        sha256_hex(signed_body)
    )
    .into_bytes()
}

/// Node signing identity for one boot.
#[derive(Debug)]
pub struct NodeSigner {
    /// Signing key pair.
    pub key: SigningKey,
    /// Lowercase hex SHA-256 node identifier.
    pub node_id: String,
    /// 32-char lowercase hex boot identifier.
    pub boot_id: String,
}

impl NodeSigner {
    /// Construct a [`NodeSigner`] after validating `boot_id`.
    pub fn new(key: SigningKey, boot_id: &str) -> Result<Self, Error> {
        if !is_lower_hex(boot_id, 32) {
            return Err(Error::Header(HEADER_BOOT));
        }
        let node_id = key.public_key().key_id();
        Ok(Self {
            key,
            node_id,
            boot_id: boot_id.to_string(),
        })
    }

    /// Sign one request and return its [`Envelope`].
    pub fn sign(
        &self,
        method: Method,
        target: &str,
        seq: u64,
        ts_ms: u64,
        signed_body: &[u8],
    ) -> Result<Envelope, Error> {
        check_target(target)?;
        let mut env = Envelope {
            node_id: self.node_id.clone(),
            boot_id: self.boot_id.clone(),
            seq,
            ts_ms,
            sig: Vec::new(),
        };
        env.sig = self
            .key
            .sign(&env.signing_input(method, target, signed_body))
            .to_vec();
        Ok(env)
    }
}

/// Request that passed every structural check prior to signature verification.
#[derive(Debug)]
pub struct Checked<'a> {
    /// Validated HTTP method.
    pub method: Method,
    /// Validated request path and optional query string.
    pub target: &'a str,
    /// Routed protocol verb.
    pub verb: Verb,
    /// Parsed request authentication headers.
    pub envelope: Envelope,
    /// Bytes covered by the request signature.
    pub signed_body: &'a [u8],
    /// Result log bytes (empty for non-result verbs).
    pub log: &'a [u8],
}

impl Checked<'_> {
    /// Verify the envelope's signature with `key`.
    pub fn verify(&self, key: &PublicKey) -> Result<(), Error> {
        self.envelope
            .verify(key, self.method, self.target, self.signed_body)
    }
}

/// Run all pre-signature structural checks on an incoming gateway request.
pub fn check_request<'a, 'h>(
    method: &str,
    target: &'a str,
    header: impl Fn(&str) -> Option<&'h str>,
    body: &'a [u8],
) -> Result<Checked<'a>, Error> {
    let method = Method::parse(method)?;
    let verb = Verb::route(method, target)?;
    let envelope = Envelope::from_headers(header)?;
    if (verb == Verb::Enroll) != (envelope.seq == 0) {
        return Err(Error::Header(HEADER_SEQ));
    }
    let (signed_body, log) = match &verb {
        Verb::Result { .. } => result::split_body(body)?,
        Verb::RawSessionSegment => raw_archive::split_body(body)?,
        other => {
            if body.len() > other.body_cap() {
                return Err(Error::TooLarge {
                    limit: other.single_body_limit(),
                    size: body.len(),
                });
            }
            (body, &body[..0])
        }
    };
    if method == Method::Post {
        json::check(signed_body)?;
    }
    Ok(Checked {
        method,
        target,
        verb,
        envelope,
        signed_body,
        log,
    })
}

/// True when `|ts_ms - server_time_ms| > MAX_SKEW_MS`.
pub fn is_clock_skewed(ts_ms: u64, server_time_ms: u64) -> bool {
    ts_ms.abs_diff(server_time_ms) > MAX_SKEW_MS
}
