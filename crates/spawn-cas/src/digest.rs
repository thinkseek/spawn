//! Algorithm-prefixed content addresses (`sha256:<64 hex>`, lowercase).

use std::fmt;
use std::io::{self, Read};
use std::str::FromStr;

use sha2::{Digest as _, Sha256};

use crate::CasError;

/// The single frozen CAS content-address algorithm (`sha256`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Algo {
    /// Hardware-accelerated SHA-256 (`sha256:<64 hex>`).
    Sha256,
}

impl Algo {
    /// Every supported algorithm, in directory order.
    pub const ALL: [Self; 1] = [Self::Sha256];

    /// The prefix and directory name under `objects/` and `chunk-index/`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
        }
    }

    /// The algorithm of that exact lowercase name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|algo| algo.name() == name)
    }

    /// An incremental hasher for this algorithm.
    pub fn hasher(self) -> Hasher {
        match self {
            Self::Sha256 => Hasher(Sha256::new()),
        }
    }
}

impl fmt::Display for Algo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// An incremental SHA-256 hasher.
#[derive(Debug, Clone)]
pub struct Hasher(Sha256);

impl Hasher {
    /// Feed `bytes`.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// The digest bytes of everything fed.
    pub fn finish_bytes(self) -> [u8; 32] {
        self.0.finalize().into()
    }

    /// The digest of everything fed, in lowercase hex.
    pub fn finish_hex(self) -> String {
        to_hex(&self.0.finalize())
    }

    /// Finalize into a [`Digest`].
    pub fn finish(self) -> Digest {
        Digest::from_raw_sha256(self.finish_bytes())
    }
}

/// Whether `text` is 64 lowercase hex digits.
pub fn is_hex64(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(is_lower_hex)
}

pub(crate) fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

pub(crate) fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

pub(crate) fn decode_hex_exact<const N: usize>(hex: &str) -> Option<[u8; N]> {
    let bytes = hex.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let mut out = [0_u8; N];
    for (slot, pair) in out.iter_mut().zip(bytes.chunks_exact(2)) {
        *slot = (decode_hex_nibble(pair[0])? << 4) | decode_hex_nibble(pair[1])?;
    }
    Some(out)
}

/// An algorithm-prefixed content address (`sha256:<64 hex>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest {
    algo: Algo,
    hex: String,
}

impl Digest {
    /// Parse `sha256:<64 hex>`, lowercase.
    pub fn parse(text: &str) -> Result<Self, CasError> {
        let bad = |reason| CasError::BadDigest {
            input: text.to_string(),
            reason,
        };
        let (algo, hex) = text
            .split_once(':')
            .ok_or_else(|| bad("no algorithm prefix"))?;
        let algo = Algo::from_name(algo).ok_or_else(|| bad("unknown algorithm"))?;
        if hex.len() != 64 {
            return Err(bad("want 64 hex digits"));
        }
        if !is_hex64(hex) {
            return Err(bad("not lowercase hex"));
        }
        Ok(Self {
            algo,
            hex: hex.to_string(),
        })
    }

    /// Construct a SHA-256 [`Digest`] from raw 32 bytes.
    pub fn from_raw_sha256(bytes: [u8; 32]) -> Self {
        Self {
            algo: Algo::Sha256,
            hex: to_hex(&bytes),
        }
    }

    /// Raw 32 digest bytes.
    pub fn as_bytes(&self) -> [u8; 32] {
        decode_hex_exact(&self.hex).expect("Digest always stores 64 lowercase hex digits")
    }

    /// The digest of `algo` and `hex` (64 lowercase hex digits).
    pub fn from_parts(algo: Algo, hex: &str) -> Result<Self, CasError> {
        Self::parse(&format!("{algo}:{hex}"))
    }

    /// The algorithm.
    pub fn algo(&self) -> Algo {
        self.algo
    }

    /// The 64 lowercase hex digits.
    pub fn hex(&self) -> &str {
        &self.hex
    }

    /// The shard: the first two hex digits.
    pub fn shard(&self) -> &str {
        &self.hex[..2]
    }

    /// An incremental hasher for this digest's algorithm.
    pub fn hasher(&self) -> Hasher {
        self.algo.hasher()
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algo, self.hex)
    }
}

impl FromStr for Digest {
    type Err = CasError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl serde::Serialize for Digest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Digest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// The SHA-256 digest of `bytes`.
pub fn sha256_of(bytes: &[u8]) -> Digest {
    Digest::from_raw_sha256(Sha256::digest(bytes).into())
}

/// The SHA-256 digest of everything `reader` yields.
pub fn sha256_reader(reader: &mut impl Read) -> io::Result<Digest> {
    let mut hasher = Hasher(Sha256::new());
    feed(&mut hasher, reader)?;
    Ok(hasher.finish())
}

fn feed(hasher: &mut Hasher, reader: &mut impl Read) -> io::Result<()> {
    thread_local! {
        static HASH_BUF: std::cell::RefCell<Box<[u8; 64 * 1024]>> =
            std::cell::RefCell::new(Box::new([0_u8; 64 * 1024]));
    }
    HASH_BUF.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            feed_with_slice(hasher, reader, guard.as_mut())
        } else {
            let mut fallback = [0_u8; 16 * 1024];
            feed_with_slice(hasher, reader, &mut fallback)
        }
    })
}

fn feed_with_slice(
    hasher: &mut Hasher,
    reader: &mut impl Read,
    buffer: &mut [u8],
) -> io::Result<()> {
    loop {
        match reader.read(buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => hasher.update(&buffer[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Proof that some bytes hashed to a digest ([`verify_reader`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified(Digest);

impl Verified {
    /// The digest the bytes hashed to.
    pub fn digest(&self) -> &Digest {
        &self.0
    }
}

fn finish_verify(hasher: Hasher, want: &Digest) -> Result<Verified, CasError> {
    let got = hasher.finish_hex();
    if got == want.hex {
        Ok(Verified(want.clone()))
    } else {
        Err(CasError::Mismatch {
            want: want.clone(),
            got: format!("{}:{got}", want.algo),
        })
    }
}

/// Hash everything `reader` yields and compare with `want`.
pub fn verify_reader(reader: &mut impl Read, want: &Digest) -> Result<Verified, CasError> {
    let mut hasher = want.hasher();
    feed(&mut hasher, reader)?;
    finish_verify(hasher, want)
}

/// A byte slice paired with its verified SHA-256 [`Digest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashedBytes<'a> {
    bytes: &'a [u8],
    digest: Digest,
}

impl<'a> HashedBytes<'a> {
    /// Hash `bytes` with SHA-256 and pair the slice with its digest.
    #[must_use]
    pub fn sha256(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            digest: sha256_of(bytes),
        }
    }

    /// The original byte slice.
    #[must_use]
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The verified SHA-256 digest of [`Self::bytes`].
    #[must_use]
    pub const fn digest(&self) -> &Digest {
        &self.digest
    }
}

/// Hash in-memory `bytes` directly and compare with `want`.
pub fn verify_bytes(bytes: &[u8], want: &Digest) -> Result<Verified, CasError> {
    let mut hasher = want.hasher();
    hasher.update(bytes);
    finish_verify(hasher, want)
}
