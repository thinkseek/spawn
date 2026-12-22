//! `spawn raw-archive keygen|list|export|decrypt`: Owner CLI for `SRW1`
//! source-encrypted verbatim raw session archives.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::OFlags;
use sha2::{Digest as _, Sha256};
use spawn_node_proto::codec::EMPTY_SHA256;
use spawn_node_proto::raw_archive::{ArchiveSecretKey, SRW1_SECKEY_PREFIX, open};
use spawn_node_proto::sigv4::{SigV4, uri_encode};
use spawn_postgres::{RawSessionFilter, RawSessionSegmentRow};
use zeroize::Zeroizing;

use crate::Flags;
use crate::config::open_store;

pub(crate) const USAGE: &str = "\
usage: spawn raw-archive pubkey --from <existing-key-file|->
       spawn raw-archive keygen --out <secret-key-file>
       spawn raw-archive list [--node <n>] [--source <k>] [--session-key <k>] [--job <id>] [--limit <n>] [--json]
       spawn raw-archive export --key <file|-> --out <dir> [--node <n>] [--source <k>] [--session-key <k>] [--job <id>] [--local-dir <dir>] [--r2-env <file>] [--bucket <name>]
       spawn raw-archive decrypt --key <file|-> --in <segment.srw1> --out <plain-file>";

pub(crate) fn command(args: &[String]) -> Result<i32, String> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(USAGE.into());
    };
    match sub.as_str() {
        "pubkey" => pubkey(rest)?,
        "keygen" => keygen(rest)?,
        "list" => list(rest)?,
        "export" => export(rest)?,
        "decrypt" => decrypt_file(rest)?,
        _ => return Err(USAGE.into()),
    }
    Ok(0)
}

fn check_allowed(flags: &Flags, allowed: &str) -> Result<(), String> {
    if let Some(bad) = flags.names().find(|n| !allowed.split(',').any(|a| a == *n)) {
        return Err(format!("unknown flag --{bad}\n{USAGE}"));
    }
    Ok(())
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    Ok(())
}

fn print_pubkey(sk: &ArchiveSecretKey) {
    let pk = sk.public_key();
    let pub_s = pk.encode();
    println!(
        "public_key: {pub_s}\nrecipient_key_id: {}\ngateway_env: SPAWN_NODE_RAW_ARCHIVE_PUBKEY={pub_s}",
        pk.key_id()
    );
}

fn pubkey(args: &[String]) -> Result<(), String> {
    let flags = Flags::parse(args)?;
    check_allowed(&flags, "from")?;
    print_pubkey(&load_secret_key(&flags.required("from")?)?);
    Ok(())
}

fn keygen(args: &[String]) -> Result<(), String> {
    let flags = Flags::parse(args)?;
    check_allowed(&flags, "out")?;
    let out_path = PathBuf::from(flags.required("out")?);
    ensure_parent(&out_path)?;
    let sk = ArchiveSecretKey::generate()?;
    let encoded_sk = Zeroizing::new(format!("{}\n", sk.encode()));
    let oflags =
        (OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC)
            .bits()
            .cast_signed();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(oflags)
        .open(&out_path)
        .map_err(|e| format!("create {} (refuses overwrite): {e}", out_path.display()))?;
    file.write_all(encoded_sk.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("write {}: {e}", out_path.display()))?;
    println!("secret_key_file: {}", out_path.display());
    print_pubkey(&sk);
    Ok(())
}

fn load_secret_key(spec: &str) -> Result<ArchiveSecretKey, String> {
    let text = if spec == "-" {
        let mut buf = Zeroizing::new(String::new());
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("read stdin: {e}"))?;
        buf
    } else {
        let path = Path::new(spec);
        let meta = fs::symlink_metadata(path).map_err(|e| format!("{spec}: {e}"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!("{spec}: must be a regular file"));
        }
        Zeroizing::new(fs::read_to_string(path).map_err(|e| format!("{spec}: {e}"))?)
    };
    let trimmed = text.trim();
    if trimmed.starts_with(SRW1_SECKEY_PREFIX) {
        ArchiveSecretKey::parse(trimmed)
    } else {
        ArchiveSecretKey::derive_from_seed(trimmed.as_bytes())
    }
}

fn query_rows(flags: &Flags, default_limit: i64) -> Result<Vec<RawSessionSegmentRow>, String> {
    let limit = flags
        .get("limit")
        .map(|s| s.parse::<i64>().map_err(|_| "--limit must be an integer"))
        .transpose()?
        .unwrap_or(default_limit);
    let [node, source, skey, job, sess, native] =
        ["node", "source", "session-key", "job", "session", "native"].map(|k| flags.get(k));
    open_store()?
        .list_raw_session_segments(&RawSessionFilter {
            node_name: node.as_deref(),
            source_kind: source.as_deref(),
            session_key: skey.as_deref(),
            job_id: job.as_deref(),
            spawn_session_id: sess.as_deref(),
            native_session_id: native.as_deref(),
            limit,
        })
        .map_err(|e| e.to_string())
}

type ListSummary = (String, String, String, usize, i64);

fn list(args: &[String]) -> Result<(), String> {
    let flags = Flags::parse_with_switches(args, &["json"])?;
    check_allowed(&flags, "node,source,session-key,job,session,native,limit")?;
    let rows = query_rows(&flags, 500)?;
    if flags.switch("json") {
        let out = serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?;
        println!("{out}");
        return Ok(());
    }
    let mut grouped: BTreeMap<(String, String, i64), ListSummary> = BTreeMap::new();
    for r in &rows {
        let e = grouped
            .entry((r.node_name.clone(), r.session_key.clone(), r.generation))
            .or_insert_with(|| {
                (
                    r.source_kind.clone(),
                    r.engine.clone(),
                    r.logical_path.clone(),
                    0,
                    0,
                )
            });
        e.3 += 1;
        e.4 += r.plain_bytes;
    }
    println!("NODE\tSOURCE\tENGINE\tGEN\tSEGS\tPLAIN_BYTES\tLOGICAL_PATH");
    for ((node, _, gen_no), (source, engine, path, segs, bytes)) in grouped {
        println!("{node}\t{source}\t{engine}\t{gen_no}\t{segs}\t{bytes}\t{path}");
    }
    Ok(())
}

fn decrypt_file(args: &[String]) -> Result<(), String> {
    let flags = Flags::parse(args)?;
    check_allowed(&flags, "key,in,out")?;
    let sk = load_secret_key(&flags.required("key")?)?;
    let (in_p, out_p) = (
        PathBuf::from(flags.required("in")?),
        PathBuf::from(flags.required("out")?),
    );
    let plain = open(
        &sk,
        &fs::read(&in_p).map_err(|e| format!("{}: {e}", in_p.display()))?,
    )?;
    ensure_parent(&out_p)?;
    fs::write(&out_p, &plain).map_err(|e| format!("{}: {e}", out_p.display()))?;
    println!(
        "decrypted {} bytes -> {} (sha256:{})",
        plain.len(),
        out_p.display(),
        sha256_hex(&plain)
    );
    Ok(())
}

fn export(args: &[String]) -> Result<(), String> {
    let flags = Flags::parse(args)?;
    check_allowed(
        &flags,
        "key,out,local-dir,r2-env,bucket,node,source,session-key,job,session,native,limit",
    )?;
    let sk = load_secret_key(&flags.required("key")?)?;
    let out_root = PathBuf::from(flags.required("out")?);
    let local_dir = flags.get("local-dir").map(PathBuf::from);
    let bucket = flags.get("bucket");
    let s3 = flags
        .get("r2-env")
        .map(|p| S3Reader::load(Path::new(&p), bucket.as_deref()))
        .transpose()?;
    let rows = query_rows(&flags, 50_000)?;
    let st = reassemble_rows(&sk, &rows, &out_root, local_dir.as_deref(), s3.as_ref())?;
    println!(
        "exported {} files ({} segments, {} plaintext bytes verified) -> {}",
        st.files,
        st.segments,
        st.plain_bytes,
        out_root.display()
    );
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExportStats {
    pub(crate) files: usize,
    pub(crate) segments: usize,
    pub(crate) plain_bytes: u64,
}

fn verify_bytes(id: i64, label: &str, data: &[u8], len: i64, sha: &str) -> Result<(), String> {
    if i64::try_from(data.len()).ok() != Some(len) || sha256_hex(data) != sha {
        return Err(format!("segment {id} {label} length or sha256 mismatch"));
    }
    Ok(())
}

pub(crate) fn reassemble_rows(
    sk: &ArchiveSecretKey,
    rows: &[RawSessionSegmentRow],
    out_root: &Path,
    local_dir: Option<&Path>,
    s3_reader: Option<&S3Reader>,
) -> Result<ExportStats, String> {
    let mut files_touched = BTreeSet::new();
    let mut stats = ExportStats::default();
    for row in rows {
        let ct = fetch_ciphertext(row, local_dir, s3_reader)?;
        verify_bytes(
            row.id,
            "ct",
            &ct,
            row.ciphertext_bytes,
            &row.ciphertext_sha256,
        )?;
        let plain = open(sk, &ct).map_err(|e| format!("segment {} decrypt: {e}", row.id))?;
        verify_bytes(row.id, "plain", &plain, row.plain_bytes, &row.plain_sha256)?;
        let dest = safe_export_path(out_root, row)?;
        ensure_parent(&dest)?;
        let mut f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&dest)
            .map_err(|e| format!("open {}: {e}", dest.display()))?;
        let off =
            u64::try_from(row.byte_offset).map_err(|_| format!("segment {} bad offset", row.id))?;
        f.seek(SeekFrom::Start(off))
            .and_then(|_| f.write_all(&plain))
            .map_err(|e| format!("write {}: {e}", dest.display()))?;
        files_touched.insert(dest);
        stats.segments += 1;
        stats.plain_bytes += plain.len() as u64;
    }
    stats.files = files_touched.len();
    Ok(stats)
}

fn fetch_ciphertext(
    row: &RawSessionSegmentRow,
    local_dir: Option<&Path>,
    s3_reader: Option<&S3Reader>,
) -> Result<Vec<u8>, String> {
    if row.storage_backend == "local" || (s3_reader.is_none() && local_dir.is_some()) {
        let root =
            local_dir.ok_or_else(|| format!("segment {} is local; pass --local-dir", row.id))?;
        let path = root.join(&row.storage_key);
        return fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()));
    }
    s3_reader
        .ok_or_else(|| format!("segment {} is in S3/R2; pass --r2-env", row.id))?
        .get_object(&row.storage_key)
}

fn safe_export_path(out_root: &Path, row: &RawSessionSegmentRow) -> Result<PathBuf, String> {
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let node: String = row
        .node_name
        .chars()
        .map(|c| if ok(c) { c } else { '_' })
        .collect();
    let dir = if matches!(node.as_str(), "" | "." | "..") {
        "node"
    } else {
        &node
    };
    let mut path = out_root.join(dir).join(format!("gen-{}", row.generation));
    for seg in row.logical_path.split('/') {
        if matches!(seg, "" | "." | "..") || seg.contains('\\') {
            return Err(format!("unsafe logical_path {:?}", row.logical_path));
        }
        path.push(seg);
    }
    Ok(path)
}

pub(crate) struct S3Reader {
    endpoint: String,
    host: String,
    bucket: String,
    region: String,
    access_key: Zeroizing<String>,
    secret_key: Zeroizing<String>,
}

fn env_pick<'a>(vars: &BTreeMap<&'a str, &'a str>, keys: &str) -> Option<&'a str> {
    keys.split(',')
        .find_map(|k| vars.get(k).copied().filter(|v| !v.is_empty()))
}

impl S3Reader {
    fn load(env_file: &Path, bucket_override: Option<&str>) -> Result<Self, String> {
        let text = Zeroizing::new(
            fs::read_to_string(env_file).map_err(|e| format!("{}: {e}", env_file.display()))?,
        );
        let vars: BTreeMap<&str, &str> = text
            .lines()
            .filter_map(|l| {
                let t = l.trim();
                (!t.is_empty() && !t.starts_with('#')).then(|| t.split_once('='))?
            })
            .map(|(k, v)| (k.trim(), v.trim().trim_matches(['"', '\''])))
            .collect();
        let req = |ks: &str| {
            env_pick(&vars, ks)
                .map(str::to_string)
                .ok_or_else(|| format!("missing {ks} in --r2-env"))
        };
        let ep_raw = req("R2_ENDPOINT,SPAWN_NODE_ARTIFACTS_S3_ENDPOINT")?;
        let endpoint = ep_raw.trim_end_matches('/').to_string();
        let host = endpoint
            .split_once("://")
            .map_or(endpoint.as_str(), |(_, r)| r)
            .split('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let bucket = match bucket_override {
            Some(b) => b.to_string(),
            None => req("SPAWN_STORE_BUCKET,SPAWN_NODE_ARTIFACTS_S3_BUCKET,R2_BUCKET")?,
        };
        let region = env_pick(&vars, "R2_REGION,SPAWN_NODE_ARTIFACTS_S3_REGION")
            .unwrap_or("auto")
            .into();
        let access_key = Zeroizing::new(req("R2_ACCESS_KEY_ID,ACCESS_KEY_ID")?);
        let secret_key = Zeroizing::new(req("R2_SECRET_ACCESS_KEY,SECRET_ACCESS_KEY")?);
        Ok(Self {
            endpoint,
            host,
            bucket,
            region,
            access_key,
            secret_key,
        })
    }

    fn get_object(&self, key: &str) -> Result<Vec<u8>, String> {
        let raw_path = format!("/{}/{}", self.bucket, key);
        let url = format!("{}{}", self.endpoint, uri_encode(&raw_path, false));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let headers = SigV4 {
            host: &self.host,
            region: &self.region,
            service: "s3",
            access_key_id: &self.access_key,
            secret_access_key: &self.secret_key,
        }
        .sign_headers("GET", &raw_path, &[], &[], EMPTY_SHA256, now);
        let mut cfg = Zeroizing::new(format!(
            "silent\nshow-error\nfail\nconnect-timeout = 15\nmax-time = 600\nurl = \"{}\"\nheader = \"Host: {}\"\n",
            url.replace('"', "\\\""),
            self.host
        ));
        for (k, v) in headers {
            let _ = writeln!(cfg, "header = \"{k}: {v}\"");
        }
        let mut child = Command::new("curl")
            .args(["--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn curl: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(cfg.as_bytes())
                .map_err(|e| format!("curl stdin: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("wait curl: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("S3 GET {key} failed: {}", err.trim()));
        }
        Ok(out.stdout)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
#[path = "raw_archive_tests.rs"]
mod tests;
