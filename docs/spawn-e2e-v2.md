# End-to-End Encrypted Browser & Node Channel (`spawn-e2e-v2`) & PKCS#8 Ed25519 Key Format Matrix

> **Status**: Phase 0 Frozen Contract (Issue [#113](https://github.com/thinkseek/spawn/issues/113) 3C & Safeguard #2).
> **Fixtures & Tests**: [`spawn-e2e-v2/`](../crates/spawn-node-proto/testdata/spawn-e2e-v2/), [`pkcs8-ed25519-v2/`](../crates/spawn-node-proto/testdata/pkcs8-ed25519-v2/),
> [`node_protocol_v1.rs`](../crates/spawn-node-proto/tests/node_protocol_v1.rs), [`fixtures.rs`](../crates/spawn-node-gateway/tests/fixtures.rs).

## 1. Cryptographic Primitives (WebCrypto + `ring` + Go Stdlib Parity)

`spawn-e2e-v2` replaces non-WebCrypto symmetric algorithms so browser clients (`window.crypto.subtle` without third-party polyfills), Rust (`ring`), and Go execute identical wire cryptography:

| Role | Primitive | Parameters |
| --- | --- | --- |
| Ephemeral Key Agreement | `X25519` (RFC 7748) | Ephemeral 32-byte scalar × responder prekey public key; low-order / all-zero shared secrets rejected |
| Identity Authentication | `Ed25519` (RFC 8032) | `key_id = lowercase_hex(SHA-256(raw_pubkey_32))` (`64` hex chars) |
| Key Derivation | `HKDF-SHA256` (RFC 5869) | Explicit 32-byte random `salt` + domain-separated UTF-8 `info` -> `32`-byte CEK |
| Authenticated Encryption | `AES-256-GCM` | `12`-byte random nonce, UTF-8 transcript `aad`, `16`-byte tag appended (`ct \|\| tag`) |
| Binary Field Encoding | Strict unpadded `base64url` (`b64u`) | No `=`, URL/fragment safe; zero custom JSON canonicalization needed for signing |

## 2. Wire Envelopes & Exact Transcript Bindings

### 2.1 Request Envelope (`spawn-e2e-v2`)

```json
{"v":"spawn-e2e-v2","from":"<64-hex>","from_pub":"<b64u 32B>","to":"<64-hex>","epoch":1795600000,"to_x25519":"<b64u 32B>",
 "channel_id":"<id>","at_ms":1795600000120,"eph":"<b64u 32B>","req_nonce":"<b64u 12B>","salt":"<b64u 32B>","ct":"<b64u ct||16B tag>","sig":"<b64u 64B>"}
```

#### Header Signing Input & AEAD AAD (`req_header`)

`\n`-joined (no trailing `\n`): `spawn-e2e-req-v2\n<from>\n<to>\n<epoch>\n<to_x25519>\n<channel_id>\n<at_ms>\n<eph>\n<req_nonce>\n<salt>`.

1. **Pre-open auth**: check `SHA-256(from_pub) == from`, allowlist, `|now_ms - at_ms| <= 120_000`, `Ed25519(from_pub, req_header, sig)` before ECDH/AEAD, `(from, req_nonce)` replay, non-zero X25519.
2. **Request KDF & AEAD**: `ikm = X25519(responder_priv, eph)`, `info = "spawn-e2e-v2:request\n" || req_header`, `key = HKDF-SHA256(ikm, salt, info, 32)`, `AES-256-GCM(key, req_nonce, req_header)`.

### 2.2 Reply Envelope (`spawn-e2e-reply-v2`)

```json
{"v":"spawn-e2e-reply-v2","from":"<64-hex>","to":"<64-hex>","channel_id":"<id>",
 "req_nonce":"<b64u 12B>","reply_nonce":"<b64u 12B>","reply_salt":"<b64u 32B>","ct":"<b64u ct||16B tag>"}
```

- **Reply KDF**: `reply_key = HKDF-SHA256(ikm, reply_salt, "spawn-e2e-v2:reply\n<req.from>\n<req.to>\n<channel_id>\n<req_nonce>\n<reply_nonce>", 32)`.
- **Reply AEAD**: `AES-256-GCM(reply_key, reply_nonce)` with `\n`-joined `aad`: `spawn-e2e-reply-v2\n<from>\n<to>\n<channel_id>\n<req_nonce>\n<reply_nonce>\n<reply_salt>`.

## 3. Browser Key Provisioning & Distribution Contract (20 Safeguards #2)

1. **Fragment-Only Delivery (`#e2e=`)**: key material travels solely in URL fragment `#e2e=<b64u>` (never query/header/cookie/API) and is scrubbed immediately via `history.replaceState`.
2. **Non-Extractable WebCrypto in `IndexedDB`**: imported with `extractable: false`, stored only in origin-scoped `IndexedDB` (never `localStorage`/`sessionStorage`/cookies/globals).
3. **Proxy Opacity**: edge proxies inspect only `v`, `from`, `to`, `epoch`, `channel_id`, `at_ms`.

## 4. Cross-Language PKCS#8 Ed25519 Key Format Matrix (`pkcs8-ed25519-v2`)

Three DER-encoded PKCS#8 `PrivateKeyInfo` layouts appear across Go, Rust `ring`, OpenSSL, and WebCrypto (`OID 1.3.101.112`, `06 03 2b 65 70`). Readers such as `spawn-node-gateway/src/primary.rs::from_pkcs8` **must accept all three**:

| Variant | Length (bytes) | ASN.1 / DER Structure | Primary Producer |
| --- | --- | --- | --- |
| `v1` | **`48`** | `30 2e 02 01 00 30 05 06 03 2b 65 70 04 22 04 20` \|\| `seed32` | Go `crypto/x509.MarshalPKCS8PrivateKey`, WebCrypto `exportKey("pkcs8")` |
| `v2_ring` | **`83`** | `30 51` \|\| `02 01 01 30 05 06 03 2b 65 70 04 22 04 20` \|\| `seed32` \|\| `81 21 00` \|\| `pub32` | Rust `ring::signature::Ed25519KeyPair::generate_pkcs8` |
| `v2_rfc8410` | **`85`** | `30 53` \|\| `02 01 01 30 05 06 03 2b 65 70 04 22 04 20` \|\| `seed32` \|\| `a1 23 03 21 00` \|\| `pub32` | OpenSSL CLI / RFC 8410 Section 7 PKCS#8 v2 |

### Mandatory Cross-Checks

1. Parsing `v1` (48 B), `v2_ring` (83 B), or `v2_rfc8410` (85 B) generated from the same 32-byte RFC 8032 seed yields identical `pubkey_raw` (32 B), `key_id`, and deterministic Ed25519 signatures.
2. Node.js / WebCrypto `crypto.subtle.importKey("pkcs8", ...)` and `node:crypto.createPrivateKey(...)` import all three encodings and derive the same SPKI (`44` bytes) and `Ed25519` signature bytes verified by Rust `ring` (`spawn-node-proto` and `spawn-node-gateway`).
3. Malformed prefixes, truncated lengths (`47`, `84`, `86`), and foreign curve OIDs (`1.3.101.113` Ed448) must be rejected (`reject.json`).
