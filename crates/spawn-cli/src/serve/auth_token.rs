//! Stateless HMAC-SHA256 viewer tokens (`sv1`), persistent device tokens (`sd1`), and `AuthPrincipal`.

use std::fmt::Write as _;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use spawn_postgres::{DeviceTokenRecord, DeviceTokenRole, validate_device_id};
use zeroize::Zeroizing;

pub(super) const VIEWER_TOKEN_PREFIX: &str = "sv1";
pub(super) const DEVICE_TOKEN_PREFIX: &str = "sd1";
const VIEWER_SUBKEY_DOMAIN: &[u8] = b"spawn.serve.readonly-viewer.hmac-sha256.v1";
const ADMIN_COMPARE_DOMAIN: &[u8] = b"spawn.serve.admin-token.compare.v1";
pub(super) const DEFAULT_VIEWER_TTL_SECS: u64 = 2 * 60 * 60;
pub(super) const MAX_VIEWER_TTL_SECS: u64 = 24 * 60 * 60;
pub(super) const DEVICE_STREAM_WINDOW: Duration = Duration::from_mins(5);
pub(super) const READONLY_MUTATION_ERROR: &str = "read-only viewer token cannot mutate state";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamDeadline {
    Unbounded,
    WallClock { expires_at_ms: i64 },
    Monotonic { closes_at: Instant },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamWindow {
    Unbounded,
    Remaining(Duration),
    Expired,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Clocks {
    pub(super) monotonic: Instant,
    pub(super) wall_ms: Option<i64>,
}

impl Clocks {
    pub(super) fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall_ms: current_epoch_ms(),
        }
    }
}

pub(super) fn stream_window(deadline: StreamDeadline, now: Clocks) -> StreamWindow {
    match deadline {
        StreamDeadline::Unbounded => StreamWindow::Unbounded,
        StreamDeadline::WallClock { expires_at_ms } => {
            let Some(now_ms) = now.wall_ms else {
                return StreamWindow::Expired;
            };
            match expires_at_ms.checked_sub(now_ms) {
                Some(remaining_ms) if remaining_ms > 0 => u64::try_from(remaining_ms)
                    .map_or(StreamWindow::Expired, |ms| {
                        StreamWindow::Remaining(Duration::from_millis(ms))
                    }),
                _ => StreamWindow::Expired,
            }
        }
        StreamDeadline::Monotonic { closes_at } => {
            match closes_at.checked_duration_since(now.monotonic) {
                Some(remaining) if !remaining.is_zero() => StreamWindow::Remaining(remaining),
                _ => StreamWindow::Expired,
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AuthPrincipal {
    LocalOwner,
    AdminToken,
    DeviceOperator {
        device_id: String,
        label: String,
        via_cookie: bool,
    },
    DeviceViewer {
        device_id: String,
        label: String,
        via_cookie: bool,
    },
    ReadOnlyViewer {
        expires_at_ms: i64,
    },
}

impl AuthPrincipal {
    pub(super) fn from_device_record(record: &DeviceTokenRecord, via_cookie: bool) -> Self {
        match record.role {
            DeviceTokenRole::Operator => Self::DeviceOperator {
                device_id: record.id.clone(),
                label: record.label.clone(),
                via_cookie,
            },
            DeviceTokenRole::Viewer => Self::DeviceViewer {
                device_id: record.id.clone(),
                label: record.label.clone(),
                via_cookie,
            },
        }
    }

    pub(super) const fn can_mutate(&self) -> bool {
        matches!(
            self,
            Self::LocalOwner | Self::AdminToken | Self::DeviceOperator { .. }
        )
    }

    pub(super) const fn credential_expires_at_ms(&self) -> Option<i64> {
        match self {
            Self::ReadOnlyViewer { expires_at_ms } => Some(*expires_at_ms),
            _ => None,
        }
    }

    pub(super) fn stream_deadline(&self, opened: Instant) -> StreamDeadline {
        match self {
            Self::LocalOwner | Self::AdminToken => StreamDeadline::Unbounded,
            Self::DeviceOperator { .. } | Self::DeviceViewer { .. } => StreamDeadline::Monotonic {
                closes_at: opened.checked_add(DEVICE_STREAM_WINDOW).unwrap_or(opened),
            },
            Self::ReadOnlyViewer { expires_at_ms } => StreamDeadline::WallClock {
                expires_at_ms: *expires_at_ms,
            },
        }
    }

    pub(super) const fn is_cookie_auth(&self) -> bool {
        matches!(
            self,
            Self::DeviceOperator {
                via_cookie: true,
                ..
            } | Self::DeviceViewer {
                via_cookie: true,
                ..
            }
        )
    }

    pub(super) fn device_id(&self) -> Option<&str> {
        match self {
            Self::DeviceOperator { device_id, .. } | Self::DeviceViewer { device_id, .. } => {
                Some(device_id.as_str())
            }
            Self::LocalOwner | Self::AdminToken | Self::ReadOnlyViewer { .. } => None,
        }
    }

    pub(super) const fn role_name(&self) -> &'static str {
        if self.can_mutate() {
            "operator"
        } else {
            "viewer"
        }
    }

    pub(super) const fn principal_name(&self) -> &'static str {
        match self {
            Self::LocalOwner => "local_owner",
            Self::AdminToken => "admin_token",
            Self::DeviceOperator { .. } => "device_operator",
            Self::DeviceViewer { .. } => "device_viewer",
            Self::ReadOnlyViewer { .. } => "readonly_viewer",
        }
    }

    pub(super) fn identity_tag(&self) -> String {
        match self {
            Self::DeviceOperator { device_id, .. } => format!("device_operator:{device_id}"),
            Self::DeviceViewer { device_id, .. } => format!("device_viewer:{device_id}"),
            _ => self.principal_name().to_string(),
        }
    }
}

pub(super) fn current_epoch_ms() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewerTokenError {
    EmptyMasterSecret,
    MalformedFormat,
    InvalidSignatureEncoding,
    InvalidSignature,
    ClockOverflow,
    Expired,
}

pub(super) fn constant_time_eq(given: &[u8], expected: &[u8]) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, ADMIN_COMPARE_DOMAIN);
    let expected_mac = hmac::sign(&key, expected);
    hmac::verify(&key, given, expected_mac.as_ref()).is_ok()
}

pub(super) fn current_epoch_secs() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|error| format!("system clock precedes Unix epoch: {error}"))
}

pub(super) fn parse_ttl_secs(input: &str) -> Result<u64, String> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Err("TTL must not be empty (expected e.g. 30m, 2h, 24h)".to_string());
    }
    let (mut i, mut total) = (0_usize, 0_u64);
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start || i >= bytes.len() {
            return Err(format!(
                "invalid TTL {input:?}: expected <digits><s|m|h|d> segments (e.g. 2h, 30m)"
            ));
        }
        let amount: u64 = input[num_start..i]
            .parse()
            .map_err(|_| format!("invalid TTL {input:?}: number overflow"))?;
        let unit_secs: u64 = match bytes[i] {
            b's' => 1,
            b'm' => 60,
            b'h' => 3_600,
            b'd' => 86_400,
            _ => {
                return Err(format!(
                    "invalid TTL unit in {input:?}: expected one of s, m, h, d"
                ));
            }
        };
        i += 1;
        let segment = amount
            .checked_mul(unit_secs)
            .ok_or_else(|| format!("TTL {input:?} overflows u64 seconds"))?;
        total = total
            .checked_add(segment)
            .ok_or_else(|| format!("TTL {input:?} overflows u64 seconds"))?;
    }
    if total == 0 {
        return Err("TTL must be greater than zero".to_string());
    }
    if total > MAX_VIEWER_TTL_SECS {
        return Err(format!(
            "TTL {input:?} ({total}s) exceeds maximum allowed viewer lifetime of 24h ({MAX_VIEWER_TTL_SECS}s)"
        ));
    }
    Ok(total)
}

fn derive_viewer_subkey(master_token: &str) -> Zeroizing<[u8; 32]> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, master_token.as_bytes());
    let digest = hmac::sign(&key, VIEWER_SUBKEY_DOMAIN);
    let mut subkey = Zeroizing::new([0_u8; 32]);
    subkey.copy_from_slice(digest.as_ref());
    subkey
}

fn viewer_signing_key(master_token: &str) -> hmac::Key {
    let subkey = derive_viewer_subkey(master_token);
    hmac::Key::new(hmac::HMAC_SHA256, &subkey[..])
}

fn secs_to_epoch_ms(secs: u64) -> Option<i64> {
    i64::try_from(secs).ok().and_then(|s| s.checked_mul(1_000))
}

pub(super) fn mint_viewer_token(
    master_token: &str,
    now_secs: u64,
    ttl_secs: u64,
) -> Result<(String, i64), String> {
    if master_token.is_empty() {
        return Err("master serve token must not be empty".to_string());
    }
    if ttl_secs == 0 || ttl_secs > MAX_VIEWER_TTL_SECS {
        return Err(format!(
            "viewer token TTL {ttl_secs}s out of allowed range 1..={MAX_VIEWER_TTL_SECS}s"
        ));
    }
    let exp_secs = now_secs
        .checked_add(ttl_secs)
        .ok_or_else(|| "viewer token expiration overflows u64".to_string())?;
    let expires_at_ms = secs_to_epoch_ms(exp_secs)
        .ok_or_else(|| "viewer token expiration overflows i64 milliseconds".to_string())?;
    let signing_input = format!("{VIEWER_TOKEN_PREFIX}.{exp_secs}");
    let tag = hmac::sign(&viewer_signing_key(master_token), signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(tag.as_ref());
    Ok((format!("{signing_input}.{sig_b64}"), expires_at_ms))
}

pub(super) fn verify_viewer_token(
    candidate: &str,
    master_token: &str,
    now_secs: u64,
) -> Result<AuthPrincipal, ViewerTokenError> {
    if master_token.is_empty() {
        return Err(ViewerTokenError::EmptyMasterSecret);
    }
    let mut parts = candidate.split('.');
    let (Some(prefix), Some(exp_part), Some(sig_part), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ViewerTokenError::MalformedFormat);
    };
    if prefix != VIEWER_TOKEN_PREFIX
        || exp_part.is_empty()
        || exp_part.starts_with('0')
        || !exp_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ViewerTokenError::MalformedFormat);
    }
    let exp_secs: u64 = exp_part
        .parse()
        .map_err(|_| ViewerTokenError::ClockOverflow)?;
    let expires_at_ms = secs_to_epoch_ms(exp_secs).ok_or(ViewerTokenError::ClockOverflow)?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_part)
        .map_err(|_| ViewerTokenError::InvalidSignatureEncoding)?;
    if sig_bytes.len() != 32 || URL_SAFE_NO_PAD.encode(&sig_bytes) != sig_part {
        return Err(ViewerTokenError::InvalidSignatureEncoding);
    }
    let signing_input = format!("{prefix}.{exp_part}");
    hmac::verify(
        &viewer_signing_key(master_token),
        signing_input.as_bytes(),
        &sig_bytes,
    )
    .map_err(|_| ViewerTokenError::InvalidSignature)?;
    if now_secs >= exp_secs {
        return Err(ViewerTokenError::Expired);
    }
    Ok(AuthPrincipal::ReadOnlyViewer { expires_at_ms })
}

pub(super) fn authenticate_bearer(
    candidate: &str,
    master_token: &str,
    now_secs: Option<u64>,
) -> Option<AuthPrincipal> {
    if !master_token.is_empty() && constant_time_eq(candidate.as_bytes(), master_token.as_bytes()) {
        return Some(AuthPrincipal::AdminToken);
    }
    verify_viewer_token(candidate, master_token, now_secs?).ok()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(super) fn hash_device_token(raw: &str) -> String {
    hex_encode(&Sha256::digest(raw.as_bytes()))
}

pub(super) fn is_device_token_format(candidate: &str) -> bool {
    let mut parts = candidate.split('.');
    let (Some(prefix), Some(device_id), Some(secret), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if prefix != DEVICE_TOKEN_PREFIX || validate_device_id(device_id).is_err() {
        return false;
    }
    URL_SAFE_NO_PAD
        .decode(secret)
        .is_ok_and(|bytes| bytes.len() == 32 && URL_SAFE_NO_PAD.encode(&bytes) == secret)
}

pub(super) fn mint_device_token() -> Result<(String, Zeroizing<String>, String), String> {
    let rng = SystemRandom::new();
    let mut id_bytes = [0_u8; 8];
    rng.fill(&mut id_bytes)
        .map_err(|_| "system randomness unavailable for device id".to_string())?;
    let mut secret_bytes = Zeroizing::new([0_u8; 32]);
    rng.fill(&mut secret_bytes[..])
        .map_err(|_| "system randomness unavailable for device secret".to_string())?;
    let device_id = format!("dev_{}", hex_encode(&id_bytes));
    let secret_b64 = Zeroizing::new(URL_SAFE_NO_PAD.encode(&secret_bytes[..]));
    let raw_token = Zeroizing::new(format!(
        "{DEVICE_TOKEN_PREFIX}.{device_id}.{}",
        &*secret_b64
    ));
    let hash_hex = hash_device_token(&raw_token);
    Ok((device_id, raw_token, hash_hex))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        AuthPrincipal, DEFAULT_VIEWER_TTL_SECS, MAX_VIEWER_TTL_SECS, StreamDeadline,
        VIEWER_TOKEN_PREFIX, ViewerTokenError, authenticate_bearer, constant_time_eq,
        derive_viewer_subkey, mint_viewer_token, parse_ttl_secs, verify_viewer_token,
    };
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ring::hmac;

    const MASTER: &str = "super-secret-master-token-for-tests";
    const NOW: u64 = 1_795_838_000;

    #[test]
    fn ttl_parser_enforces_units_bounds_and_max_24h() {
        for (raw, secs) in [
            ("1s", 1),
            ("30m", 1_800),
            ("2h", DEFAULT_VIEWER_TTL_SECS),
            ("1h30m", 5_400),
            ("24h", MAX_VIEWER_TTL_SECS),
            ("1d", MAX_VIEWER_TTL_SECS),
        ] {
            assert_eq!(parse_ttl_secs(raw), Ok(secs));
        }
        for bad in [
            "",
            "0s",
            "0h",
            "120",
            "24h1s",
            "25h",
            "2d",
            "-1h",
            "2h ",
            " 2h",
            "2x",
            "h",
            "99999999999999999999h",
        ] {
            assert!(parse_ttl_secs(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn minted_token_is_header_safe_domain_separated_and_deterministic() {
        let (tok, exp_ms) = mint_viewer_token(MASTER, NOW, 7_200).expect("mint");
        assert_eq!(exp_ms, i64::try_from(NOW + 7_200).expect("i64") * 1_000);
        assert!(tok.starts_with(&format!("{VIEWER_TOKEN_PREFIX}.{}.", NOW + 7_200)));
        assert!(!tok.contains(MASTER) && tok.bytes().all(|b| b.is_ascii_graphic()));
        assert!(!tok.contains(['+', '/', '=']));
        assert_eq!(
            mint_viewer_token(MASTER, NOW, 7_200).unwrap(),
            (tok.clone(), exp_ms)
        );

        let raw_key = hmac::Key::new(hmac::HMAC_SHA256, MASTER.as_bytes());
        let raw_sig = URL_SAFE_NO_PAD.encode(hmac::sign(
            &raw_key,
            format!("sv1.{}", NOW + 7_200).as_bytes(),
        ));
        assert_ne!(tok.rsplit('.').next(), Some(raw_sig.as_str()));
        assert_ne!(&derive_viewer_subkey(MASTER)[..], MASTER.as_bytes());
    }

    #[test]
    fn verify_and_authenticate_enforce_expiry_tamper_and_format_fail_closed() {
        let (tok, exp_ms) = mint_viewer_token(MASTER, NOW, 3_600).expect("mint");
        let ok_viewer = Ok(AuthPrincipal::ReadOnlyViewer {
            expires_at_ms: exp_ms,
        });
        assert_eq!(verify_viewer_token(&tok, MASTER, NOW), ok_viewer);
        assert_eq!(verify_viewer_token(&tok, MASTER, NOW + 3_599), ok_viewer);
        for expired_at in [NOW + 3_600, NOW + 5_000] {
            assert_eq!(
                verify_viewer_token(&tok, MASTER, expired_at),
                Err(ViewerTokenError::Expired)
            );
        }
        assert_eq!(
            verify_viewer_token(&tok, "wrong-secret", NOW),
            Err(ViewerTokenError::InvalidSignature)
        );
        assert_eq!(
            verify_viewer_token(&tok, "", NOW),
            Err(ViewerTokenError::EmptyMasterSecret)
        );

        let mut flipped = tok.clone().into_bytes();
        let last = flipped.len() - 1;
        flipped[last] = if flipped[last] == b'A' { b'B' } else { b'A' };
        let sig_res = verify_viewer_token(&String::from_utf8(flipped).unwrap(), MASTER, NOW);
        assert!(matches!(
            sig_res,
            Err(ViewerTokenError::InvalidSignature | ViewerTokenError::InvalidSignatureEncoding)
        ));

        let tampered_exp = format!("sv1.{}.{}", NOW + 9_999, tok.rsplit('.').next().unwrap());
        assert_eq!(
            verify_viewer_token(&tampered_exp, MASTER, NOW),
            Err(ViewerTokenError::InvalidSignature)
        );
        for bad in [
            "",
            MASTER,
            "sv1.100",
            "sv1.100.abc.def",
            "sv2.9999999999.abc",
            "sv1.01795838000.abc",
            "sv1.0.abc",
            "sv1.-1.abc",
            "sv1.1795838000.",
            "sv1.1795838000.not_32_bytes",
        ] {
            assert!(verify_viewer_token(bad, MASTER, NOW).is_err(), "{bad:?}");
        }

        let admin = authenticate_bearer(MASTER, MASTER, Some(NOW));
        assert_eq!(admin, Some(AuthPrincipal::AdminToken));
        assert!(admin.as_ref().is_some_and(AuthPrincipal::can_mutate));
        let opened = Instant::now();
        for unbounded in [AuthPrincipal::LocalOwner, AuthPrincipal::AdminToken] {
            assert_eq!(unbounded.stream_deadline(opened), StreamDeadline::Unbounded);
            assert_eq!(unbounded.credential_expires_at_ms(), None);
        }

        let viewer = authenticate_bearer(&tok, MASTER, Some(NOW)).unwrap();
        assert_eq!(
            viewer,
            AuthPrincipal::ReadOnlyViewer {
                expires_at_ms: exp_ms
            }
        );
        assert!(!viewer.can_mutate());
        for t in [opened, opened + Duration::from_hours(2)] {
            assert_eq!(
                viewer.stream_deadline(t),
                StreamDeadline::WallClock {
                    expires_at_ms: exp_ms
                }
            );
        }
        assert_eq!(viewer.credential_expires_at_ms(), Some(exp_ms));
        for (cand, now) in [
            (tok.as_str(), Some(NOW + 3_600)),
            (tok.as_str(), None),
            (tampered_exp.as_str(), Some(NOW)),
        ] {
            assert_eq!(authenticate_bearer(cand, MASTER, now), None);
        }
    }

    #[test]
    fn device_token_mint_format_hash_and_principal_capabilities() {
        let (dev_id, raw, hash_hex) = super::mint_device_token().expect("mint device token");
        assert!(raw.starts_with("sd1.dev_") && super::is_device_token_format(&raw));
        assert_eq!(hash_hex.len(), 64);
        assert_eq!(super::hash_device_token(&raw), hash_hex);
        for bad in [
            "",
            "sv1.1795838000.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "sd1.bad_id.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "sd1.dev_0123456789abcdef.short",
            &format!("sd1.{dev_id}.bad!"),
        ] {
            assert!(!super::is_device_token_format(bad), "{bad:?}");
        }

        let op = AuthPrincipal::DeviceOperator {
            device_id: dev_id.clone(),
            label: "iPad".into(),
            via_cookie: true,
        };
        assert!(op.can_mutate() && op.is_cookie_auth());
        assert_eq!(op.device_id(), Some(dev_id.as_str()));
        assert_eq!(
            (op.role_name(), op.principal_name()),
            ("operator", "device_operator")
        );

        let vw = AuthPrincipal::DeviceViewer {
            device_id: dev_id,
            label: "Display".into(),
            via_cookie: false,
        };
        assert!(!vw.can_mutate() && !vw.is_cookie_auth());
        assert_eq!(
            (vw.role_name(), vw.principal_name()),
            ("viewer", "device_viewer")
        );
    }

    #[test]
    fn device_streams_close_after_a_bounded_window_while_the_credential_never_lapses() {
        let devices = [
            AuthPrincipal::DeviceOperator {
                device_id: "dev_0123456789abcdef".into(),
                label: "iPad".into(),
                via_cookie: true,
            },
            AuthPrincipal::DeviceViewer {
                device_id: "dev_fedcba9876543210".into(),
                label: "Display".into(),
                via_cookie: false,
            },
        ];
        assert_eq!(super::DEVICE_STREAM_WINDOW, Duration::from_mins(5));
        let opened = Instant::now();
        for device in &devices {
            for t in [opened, opened + Duration::from_secs(1)] {
                assert_eq!(
                    device.stream_deadline(t),
                    StreamDeadline::Monotonic {
                        closes_at: t + super::DEVICE_STREAM_WINDOW
                    }
                );
            }
            assert_eq!(device.credential_expires_at_ms(), None);
        }
    }

    #[test]
    fn constant_time_eq_compares_bytes_accurately() {
        assert!(constant_time_eq(b"abc", b"abc"));
        for other in [&b"abd"[..], b"ab", b""] {
            assert!(!constant_time_eq(other, b"abc"));
        }
    }

    #[test]
    fn mint_rejects_empty_secret_and_overlong_or_overflowing_ttls() {
        for (secret, now, ttl) in [
            ("", NOW, 60),
            (MASTER, NOW, 0),
            (MASTER, NOW, MAX_VIEWER_TTL_SECS + 1),
            (MASTER, u64::MAX - 10, 60),
        ] {
            assert!(mint_viewer_token(secret, now, ttl).is_err());
        }
    }
}
