//! The request envelope (section 2.2): the target's grammar, the five
//! `Spawn-Node-*` headers, the eight-line signing input, the verbs and
//! their body caps. Everything structural is refused (`400 bad_request`)
//! before any signature is checked or any body parsed.

use crate::codec::{is_lower_hex, parse_decimal, sha256_hex};
use crate::keys::{PublicKey, SigningKey, decode_signature};
use crate::{Error, Limit, cas_sync, json, result};
use spawn_cas::Digest;

/// The first line of the request signing input.
pub const REQUEST_PREFIX: &str = "spawn-node-req-v1";
/// Every target starts with this.
pub use spawn_core::node_proto::target::{
    MAX_PATH_TAIL, MAX_QUERY, PATH_PREFIX, check_target, is_job_id, strip_public_prefix,
};
/// The largest `|ts_ms − server_time_ms|` the gateway takes (`409 clock_skew`).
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
/// The five request headers, in the order a client writes them.
pub const REQUEST_HEADERS: [&str; 5] = [
    HEADER_NODE_ID,
    HEADER_BOOT,
    HEADER_SEQ,
    HEADER_TS,
    HEADER_SIG,
];

/// The three HTTP methods v1 has.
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
    /// Exactly `GET`, `POST`, or `PUT`, upper case (rule 2).
    pub fn parse(text: &str) -> Result<Self, Error> {
        match text {
            "GET" => Ok(Self::Get),
            "POST" => Ok(Self::Post),
            "PUT" => Ok(Self::Put),
            _ => Err(Error::Method),
        }
    }

    /// Returns the uppercase HTTP method name (`GET`, `POST`, or `PUT`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
        }
    }
}

/// What a request asks for, from its method and target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verb {
    /// `POST /node/v1/enroll` (section 2.5), seq 0.
    Enroll,
    /// `POST /node/v1/heartbeat`.
    Heartbeat,
    /// `POST /node/v1/spec`.
    Spec,
    /// `POST /node/v1/agent-events`.
    AgentEvents,
    /// `GET /node/v1/terminal-bridge` (upgraded to WebSocket `spawn-node-bridge.v1`).
    TerminalBridge,
    /// `GET /node/v1/artifacts/<algo:hex>`.
    Artifact(Digest),
    /// `GET /node/v1/registry-manifest`.
    RegistryManifest,
    /// `POST /node/v1/jobs/<job_id>/result`.
    Result {
        /// Job identifier whose execution result is being reported.
        job_id: String,
    },
    /// `POST /node/v1/cas/have`.
    CasHave,
    /// `POST /node/v1/cas/batch-get`: signed JSON digest list, SCB1 binary
    /// record stream answer (`spawn-cas-batch-v1`).
    CasBatchGet,
    /// `PUT /node/v1/cas/batch-put?job_id=...&lease_epoch=...`: SCB1 binary
    /// entry stream, signed JSON counts answer. The query carries only the
    /// lease binding (no `kind`: each binary entry carries its own tag).
    CasBatchPut {
        /// Lease-binding query parameters (strict `parse_get` grammar).
        query: cas_sync::CasObjectQuery,
    },
    /// `GET /node/v1/cas/objects/<sha256:64hex>?job_id=...&lease_epoch=...&kind=...`.
    CasObjectGet {
        /// Digest of the requested CAS object or chunk index.
        digest: Digest,
        /// Lease-binding query parameters.
        query: cas_sync::CasObjectQuery,
    },
    /// `PUT /node/v1/cas/objects/<sha256:64hex>?job_id=...&lease_epoch=...&kind=...`.
    CasObjectPut {
        /// Digest of the uploaded CAS object or chunk index.
        digest: Digest,
        /// Lease-binding and kind query parameters.
        query: cas_sync::CasObjectQuery,
    },
    /// `POST /node/v1/jobs/<job_id>/checkpoint`.
    Checkpoint {
        /// Job identifier reporting a durable CAS checkpoint.
        job_id: String,
    },
}

impl Verb {
    /// The verb of a checked target ([`check_target`] first); an unknown
    /// route or the wrong method is a bad request.
    pub fn route(method: Method, target: &str) -> Result<Self, Error> {
        check_target(target)?;
        let (path, raw_query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (target, None),
        };
        let tail = &path[PATH_PREFIX.len()..];
        let verb = match tail {
            "enroll" => Self::Enroll,
            "heartbeat" => Self::Heartbeat,
            "spec" => Self::Spec,
            "agent-events" => Self::AgentEvents,
            "terminal-bridge" => {
                if raw_query.is_some() {
                    return Err(Error::Target);
                }
                Self::TerminalBridge
            }
            "registry-manifest" => Self::RegistryManifest,
            "cas/have" => Self::CasHave,
            // SCB1 batch routes are exact tails: they never collide with
            // the `cas/objects/<digest>` prefix arm below.
            "cas/batch-get" => Self::CasBatchGet,
            "cas/batch-put" => Self::CasBatchPut {
                // The batch query carries only job_id + lease_epoch (strict
                // GET grammar, exactly one `&`, no `kind`): each binary
                // entry carries its own kind tag.
                query: cas_sync::CasObjectQuery::parse_get(raw_query)?,
            },
            _ => {
                if let Some(digest) = tail.strip_prefix("artifacts/") {
                    Self::Artifact(Digest::parse(digest).map_err(|_| Error::Target)?)
                } else if let Some(digest_str) = tail.strip_prefix("cas/objects/") {
                    cas_sync::check_sha256_digest(digest_str).map_err(|_| Error::Target)?;
                    let digest = Digest::parse(digest_str).map_err(|_| Error::Target)?;
                    match method {
                        // Strict GET grammar (Go parity): exactly job_id +
                        // lease_epoch, one `&`, no `kind`.
                        Method::Get => Self::CasObjectGet {
                            digest,
                            query: cas_sync::CasObjectQuery::parse_get(raw_query)?,
                        },
                        Method::Put => Self::CasObjectPut {
                            digest,
                            query: cas_sync::CasObjectQuery::parse(raw_query, true)?,
                        },
                        Method::Post => return Err(Error::Method),
                    }
                } else if let Some(job_id) = tail
                    .strip_prefix("jobs/")
                    .and_then(|rest| rest.strip_suffix("/result"))
                    .filter(|job_id| is_job_id(job_id))
                {
                    Self::Result {
                        job_id: job_id.to_string(),
                    }
                } else if let Some(job_id) = tail
                    .strip_prefix("jobs/")
                    .and_then(|rest| rest.strip_suffix("/checkpoint"))
                    .filter(|job_id| is_job_id(job_id))
                {
                    Self::Checkpoint {
                        job_id: job_id.to_string(),
                    }
                } else {
                    return Err(Error::Target);
                }
            }
        };
        if verb.method() == method {
            Ok(verb)
        } else {
            Err(Error::Method)
        }
    }

    /// Returns the HTTP method required by this verb.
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

    /// The largest body this verb may carry (section 3's table).
    pub fn body_cap(&self) -> usize {
        match self {
            Self::Enroll => Limit::Enroll.bytes(),
            Self::Heartbeat => Limit::Beat.bytes(),
            Self::Spec => Limit::Spec.bytes(),
            Self::AgentEvents => Limit::AgentEvents.bytes(),
            Self::Artifact(_)
            | Self::RegistryManifest
            | Self::TerminalBridge
            | Self::CasObjectGet { .. } => 0,
            // The metadata line, its newline, the log and an agent's bundle.
            Self::Result { .. } => {
                Limit::ResultMeta.bytes()
                    + 1
                    + Limit::ResultLog.bytes()
                    + Limit::ResultBundle.bytes()
            }
            Self::CasHave => Limit::CasHave.bytes(),
            Self::CasBatchGet => Limit::CasBatchGet.bytes(),
            Self::CasBatchPut { .. } => Limit::CasBatch.bytes(),
            Self::CasObjectPut { .. } => Limit::CasObject.bytes(),
            Self::Checkpoint { .. } => Limit::Checkpoint.bytes(),
        }
    }
}

/// The five header values of one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// 64 lowercase hex: SHA-256 of the node's raw public key.
    pub node_id: String,
    /// 32 lowercase hex.
    pub boot_id: String,
    /// 1.., strictly increasing within a boot; 0 for enroll.
    pub seq: u64,
    /// Unix ms, the node's clock plus its learned offset.
    pub ts_ms: u64,
    /// The raw 64-byte signature.
    pub sig: Vec<u8>,
}

impl Envelope {
    /// The envelope from its headers; `header` looks a name up
    /// (case-insensitively, as HTTP does) and gives its single value.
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

    /// The headers to send, in [`REQUEST_HEADERS`] order.
    pub fn to_headers(&self) -> [(&'static str, String); 5] {
        [
            (HEADER_NODE_ID, self.node_id.clone()),
            (HEADER_BOOT, self.boot_id.clone()),
            (HEADER_SEQ, self.seq.to_string()),
            (HEADER_TS, self.ts_ms.to_string()),
            (HEADER_SIG, crate::codec::b64u(&self.sig)),
        ]
    }

    /// The eight-line signing input of this envelope over `signed_body`.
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

    /// Verifies the signature against `key`, which must also be the key
    /// `node_id` names.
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

/// The signed bytes of a request: eight ASCII lines, each ended by `\n`.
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

/// A node's identity for one boot: its key and the boot id.
#[derive(Debug)]
pub struct NodeSigner {
    /// Signing key pair for this node.
    pub key: SigningKey,
    /// Lowercase hex SHA-256 node identifier derived from [`SigningKey`].
    pub node_id: String,
    /// 32-char lowercase hex identifier for the current boot.
    pub boot_id: String,
}

impl NodeSigner {
    /// Builds a [`NodeSigner`] after verifying `boot_id` is 32 lowercase hex digits.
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

    /// The envelope of one request. `signed_body` is the whole body, or the
    /// metadata line of a result (rule 5).
    pub fn sign(
        &self,
        method: Method,
        target: &str,
        seq: u64,
        ts_ms: u64,
        signed_body: &[u8],
    ) -> Result<Envelope, Error> {
        check_target(target)?;
        let mut envelope = Envelope {
            node_id: self.node_id.clone(),
            boot_id: self.boot_id.clone(),
            seq,
            ts_ms,
            sig: Vec::new(),
        };
        envelope.sig = self
            .key
            .sign(&envelope.signing_input(method, target, signed_body))
            .to_vec();
        Ok(envelope)
    }
}

/// A request that passed every structural check: target, method, headers,
/// size cap, strict JSON. Its signature is not checked yet
/// ([`Checked::verify`]), because the key comes from the ledger (or, for
/// enroll, from the body).
#[derive(Debug)]
pub struct Checked<'a> {
    /// Validated HTTP method.
    pub method: Method,
    /// Validated request path and optional query string.
    pub target: &'a str,
    /// Routed protocol verb for this request.
    pub verb: Verb,
    /// Parsed request authentication headers.
    pub envelope: Envelope,
    /// The bytes the signature covers.
    pub signed_body: &'a [u8],
    /// A result's log bytes; empty for every other verb.
    pub log: &'a [u8],
}

impl Checked<'_> {
    /// Verifies the envelope's signature with `key`.
    pub fn verify(&self, key: &PublicKey) -> Result<(), Error> {
        self.envelope
            .verify(key, self.method, self.target, self.signed_body)
    }
}

/// Every check the gateway makes before any work: the target's grammar,
/// the route and method, the five headers, `seq` 0 for enroll only, the
/// verb's size cap, an empty GET body, strict JSON for every JSON body (a
/// result's metadata line). A failure here is `400 bad_request`, or
/// `413 too_large` for a result over its caps ([`Error::refusal`]).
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
        Verb::Result { .. } => {
            let (meta, log) = result::split_body(body)?;
            (meta, log)
        }
        other => {
            let cap = other.body_cap();
            if body.len() > cap {
                return Err(Error::TooLarge {
                    limit: match other {
                        Verb::Enroll => Limit::Enroll,
                        Verb::Heartbeat => Limit::Beat,
                        Verb::Spec => Limit::Spec,
                        Verb::AgentEvents => Limit::AgentEvents,
                        Verb::CasHave => Limit::CasHave,
                        Verb::CasBatchGet => Limit::CasBatchGet,
                        Verb::CasBatchPut { .. } => Limit::CasBatch,
                        Verb::CasObjectPut { .. } => Limit::CasObject,
                        Verb::Checkpoint { .. } => Limit::Checkpoint,
                        _ => Limit::GetBody,
                    },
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

/// True when a request's `ts_ms` is too far from the server's clock
/// (`409 clock_skew`).
pub fn is_clock_skewed(ts_ms: u64, server_time_ms: u64) -> bool {
    ts_ms.abs_diff(server_time_ms) > MAX_SKEW_MS
}
