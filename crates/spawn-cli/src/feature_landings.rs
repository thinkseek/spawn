//! Which first-parent commits of main touched each feature-map card: the
//! release-built `feature-landings.json` ([`Landings`]).
//!
//! `spawn features landings` reads the first-parent history of the release
//! commit (`git log --first-parent HEAD`, each merge seen as its diff
//! against main) and lists, for every card of the registry, the commits
//! that touched its deliverable files ([`deliverable_files`]), newest first,
//! each with its time on main and the pull request it merged. The release
//! ships the file beside `feature-coverage.json`, and the feature map reads
//! it there: a merge on main is a landing even on a control plane that holds
//! neither the factory's ledger of it nor the mission's source repository.
//!
//! The file holds facts about main, never a state: which cards those
//! commits implement is the feature map's rule.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spawn_core::feature_coverage::FeatureRegistry;

/// The file's name, beside `feature-coverage.json` in a release.
pub(crate) const LANDINGS_FILE: &str = "feature-landings.json";

/// The format this build writes and reads.
pub(crate) const LANDINGS_SCHEMA_VERSION: u32 = 1;

/// The largest file read. An entry is about 75 bytes; 50 cards over 1,232
/// first-parent commits wrote 0.4 MB.
const MAX_LANDINGS_BYTES: u64 = 16 * 1024 * 1024;

/// The `git log` format [`parse_log`] reads: a record separator, then the
/// commit, its committer time (seconds) and its subject, unit-separated.
const LOG_FORMAT: &str = "--format=%x1e%H%x1f%ct%x1f%s";

/// One first-parent commit of main that touched a card's deliverable files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MainCommit {
    /// The commit id.
    pub(crate) sha: String,
    /// When it landed on main: its committer time, in milliseconds.
    pub(crate) at_ms: i64,
    /// The pull request it merged, when its subject names one
    /// ([`pull_request_of`]).
    pub(crate) pr: Option<u64>,
}

/// A release's landings: the commit whose first-parent history was read,
/// and every card of the registry with the commits that touched its
/// deliverable files, newest on main first (none when no commit did).
///
/// `registry_sha256` binds this file to the exact bytes of the release's
/// `registry.json`, and `deliverables` is the canonical per-card file set
/// the runtime binds a local mission card to before it inherits this card's
/// main history. Both are required: a landings file without the binding is
/// not a release artifact this build trusts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Landings {
    pub(crate) schema_version: u32,
    pub(crate) head: String,
    /// Lowercase 64-hex SHA-256 of the exact `registry.json` bytes.
    pub(crate) registry_sha256: String,
    /// Canonical normalized deliverable paths per card id, 1:1 with
    /// [`Landings::cards`]; each list is strictly sorted and deduplicated.
    pub(crate) deliverables: BTreeMap<String, Vec<String>>,
    pub(crate) cards: BTreeMap<String, Vec<MainCommit>>,
}

/// One first-parent commit as `git log` printed it, with the paths it
/// touched against its first parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LoggedCommit {
    pub(crate) commit: MainCommit,
    pub(crate) paths: Vec<String>,
}

/// Documentation: a `docs/` tree, Markdown or plain text.
pub(crate) fn is_documentation_path(path: &str) -> bool {
    path.starts_with("docs/")
        || Path::new(path)
            .extension()
            .is_some_and(|extension| extension == "md" || extension == "txt")
}

/// The files a card delivers, a change to any of which is a landing of it:
/// its code, configuration and scripts. Its documentation counts only when
/// documentation is all it lists: a documentation card delivers its
/// documents, while a doc beside code ships none of the code.
///
/// Every declared path is already a strict canonical repository path — the
/// same grammar [`is_canonical_relative_path`] enforces and
/// `spawn_core::feature_coverage::normalize_repo_path` implements — so the
/// strings are exactly the repository paths Git prints for tracked files.
/// Leading `./` is NOT accepted here: a registry carrying one is refused by
/// [`validate_registry_deliverable_paths`] before any history scan, which
/// keeps the landings grammar 1:1 with the coverage scanner's.
pub(crate) fn deliverable_files(files: &[String]) -> Vec<&str> {
    let canonical: Vec<&str> = files.iter().map(String::as_str).collect();
    let code: Vec<&str> = canonical
        .iter()
        .copied()
        .filter(|path| !is_documentation_path(path))
        .collect();
    if code.is_empty() { canonical } else { code }
}

/// The canonical deliverable set of a card's declared files: the same
/// [`deliverable_files`] rule (code wins; docs only when no code exists),
/// applied to paths that already satisfy the strict canonical grammar, then
/// sorted and deduplicated.
///
/// This is the exact set the release stores in `landings.deliverables`, the
/// exact set it matches `git log` paths against while scanning history, and
/// the exact set the runtime compares a local mission card's active files
/// against before the card may inherit the release's main history. An empty
/// input (or a card with no files) yields an empty list; an empty list is a
/// valid binding for a file-less card.
pub(crate) fn normalized_deliverables(files: &[String]) -> Vec<String> {
    let canonical: BTreeSet<String> = deliverable_files(files)
        .into_iter()
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect();
    canonical.into_iter().collect()
}

/// Lowercase 64-hex SHA-256 of exact file bytes.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// SHA-256 of the exact bytes at `path`.
pub(crate) fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

/// A lowercase 64-hex SHA-256 digest.
pub(crate) fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A canonical deliverable path stored in a landings file or declared in a
/// registry must be a clean relative repository path. This is the exact
/// string-segment rule the packager's `jq` predicates enforce in
/// `scripts/fleet-build-manifest.sh` (`is_clean_rel_path`), kept 1:1 with
/// it and with `spawn_core::feature_coverage::normalize_repo_path` (this
/// copy additionally refuses backslashes, which the core normalizer maps to
/// `/`):
///
/// * non-empty;
/// * no control characters (tab, newline, NUL, …);
/// * no leading `/` (an absolute path);
/// * no trailing `/` and no repeated `//` (an empty `/`-segment);
/// * no Windows drive prefix `^[A-Za-z]:`;
/// * no backslash (a Windows separator that is a legal but non-portable
///   filename on the release builders);
/// * no `/`-split segment equal to `.` or `..` — including a leading
///   `./`, which the coverage scanner already rejects as a `.` segment.
pub(crate) fn is_canonical_relative_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') {
        return false;
    }
    if path.chars().any(char::is_control) {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return false;
    }
    path.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// The GitHub pull request a first-parent commit merged: the `(#N)` a
/// squash merge ends its subject with, or the `N` of `Merge pull request #N
/// from ...`. An issue named elsewhere in the subject (`Part of #263`) or a
/// mission task (`Merge Task #598`) is not one.
pub(crate) fn pull_request_of(subject: &str) -> Option<u64> {
    let subject = subject.trim_end();
    let digits = if let Some(rest) = subject.strip_prefix("Merge pull request #") {
        rest.split(|c: char| !c.is_ascii_digit()).next()?
    } else {
        let inner = subject.strip_suffix(')')?;
        &inner[inner.rfind("(#")? + 2..]
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|number| *number > 0)
}

/// A full commit id: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
pub(crate) fn is_commit_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The commits of `git log -z --name-only` output in [`LOG_FORMAT`], in its
/// order. Each record is a header token (`\x1e<sha>\x1f<seconds>\x1f<subject>`)
/// and the NUL-terminated paths after it, the first of which git begins on
/// a new line.
pub(crate) fn parse_log(text: &str) -> Result<Vec<LoggedCommit>, String> {
    let mut commits: Vec<LoggedCommit> = Vec::new();
    for token in text.split('\0') {
        if let Some(header) = token.strip_prefix('\x1e') {
            commits.push(LoggedCommit {
                commit: parse_header(header)?,
                paths: Vec::new(),
            });
            continue;
        }
        let Some(current) = commits.last_mut() else {
            if token.trim().is_empty() {
                continue;
            }
            return Err(format!(
                "git log printed a path before any commit: {token:?}"
            ));
        };
        let path = if current.paths.is_empty() {
            token.strip_prefix('\n').unwrap_or(token)
        } else {
            token
        };
        if !path.is_empty() {
            current.paths.push(path.to_string());
        }
    }
    Ok(commits)
}

fn parse_header(header: &str) -> Result<MainCommit, String> {
    let mut parts = header.splitn(3, '\x1f');
    let (Some(sha), Some(seconds), Some(subject)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(format!(
            "git log printed a malformed commit header: {header:?}"
        ));
    };
    if !is_commit_id(sha) {
        return Err(format!("git log printed {sha:?} where a commit id belongs"));
    }
    let seconds: i64 = seconds
        .parse()
        .map_err(|_| format!("git log printed the time {seconds:?} for {sha}"))?;
    Ok(MainCommit {
        sha: sha.to_string(),
        at_ms: seconds.saturating_mul(1000),
        pr: pull_request_of(subject),
    })
}

/// Every card of `registry` with the commits of `log` (main's first-parent
/// history of `head`, newest first) that touched its deliverable files, plus
/// the canonical deliverable set of every card and the registry digest the
/// whole file is bound to.
pub(crate) fn landings_of(
    head: &str,
    log: &[LoggedCommit],
    registry: &FeatureRegistry,
    registry_sha256: &str,
) -> Landings {
    let mut cards = BTreeMap::new();
    let mut deliverables = BTreeMap::new();
    for card in &registry.features {
        // One canonical set serves both the stored binding and the history
        // match: registry paths are validated as strict canonical repository
        // paths up front, so they are exactly the paths Git prints, or the
        // card would silently lose its whole main history.
        let canonical = normalized_deliverables(&card.files);
        let files: BTreeSet<&str> = canonical.iter().map(String::as_str).collect();
        let commits = log
            .iter()
            .filter(|logged| {
                logged
                    .paths
                    .iter()
                    .any(|path| files.contains(path.as_str()))
            })
            .map(|logged| logged.commit.clone())
            .collect();
        cards.insert(card.id.clone(), commits);
        deliverables.insert(card.id.clone(), canonical);
    }
    Landings {
        schema_version: LANDINGS_SCHEMA_VERSION,
        head: head.to_string(),
        registry_sha256: registry_sha256.to_string(),
        deliverables,
        cards,
    }
}

/// Validate every registry card's raw declared files against the same strict
/// segment rules the reader ([`is_canonical_relative_path`]) and the
/// packager's `jq` enforce, and reject duplicate feature ids. Every path is
/// checked exactly as written — no `./` stripping or other canonicalization:
/// the registry is the build-time source of truth and its `files` strings
/// must already be the exact repository paths Git prints. A leading `./`, a
/// repeated `//`, a control character or a `.`/`..` segment fails the build
/// (and the runtime release binding) rather than shipping a landings file the
/// reader or packager must reject.
pub(crate) fn validate_registry_deliverable_paths(
    registry: &FeatureRegistry,
) -> Result<(), String> {
    let mut seen_ids = BTreeSet::new();
    for feature in &registry.features {
        if !seen_ids.insert(feature.id.as_str()) {
            return Err(format!(
                "registry has duplicate feature id {:?}; feature ids must be unique",
                feature.id
            ));
        }
        for declared in &feature.files {
            if !is_canonical_relative_path(declared) {
                return Err(format!(
                    "registry feature {} declares deliverable {declared:?}; it is not a clean \
                     strict canonical repository-relative path (reject control characters, empty, \
                     leading or trailing '/', repeated '//', '.'/'..' segments including a leading \
                     './', Windows drive prefix and backslash)",
                    feature.id
                ));
            }
        }
    }
    Ok(())
}

/// The landings of `registry`'s cards in the first-parent history of
/// `root`'s HEAD (the release commit). `registry_path` is the exact registry
/// file whose bytes are digested into the binding. A shallow clone is
/// refused: its history stops at the graft, whose diff lists every file, so
/// every card would seem to have landed there.
pub(crate) fn build(
    root: &Path,
    registry_path: &Path,
    registry: &FeatureRegistry,
) -> Result<Landings, String> {
    validate_registry_deliverable_paths(registry)?;
    if git(root, &["rev-parse", "--is-shallow-repository"])?.trim() != "false" {
        return Err(format!(
            "{} is a shallow clone: its first-parent history of main is cut short; \
             fetch the whole history (git fetch --unshallow) and build again",
            root.display()
        ));
    }
    let head = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?
        .trim()
        .to_string();
    if !is_commit_id(&head) {
        return Err(format!(
            "git rev-parse HEAD in {} printed {head:?}",
            root.display()
        ));
    }
    let registry_sha256 = sha256_file_hex(registry_path)?;
    let log = parse_log(&git(
        root,
        &[
            "log",
            "--first-parent",
            "--no-renames",
            "--diff-merges=first-parent",
            "--name-only",
            "-z",
            LOG_FORMAT,
            &head,
            "--",
        ],
    )?)?;
    Ok(landings_of(&head, &log, registry, &registry_sha256))
}

/// `git -C <root> <args>`'s standard output.
fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = crate::sources::controller_git()
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|error| format!("git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} in {} failed: {}",
            args.first().copied().unwrap_or_default(),
            root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Read and check a landings document from an already-opened file.
/// `display_path` names the file in error messages (it may be a logical
/// release path while `file` is a pinned `O_NOFOLLOW` descriptor). The
/// descriptor is fstat-checked to be a regular file, the bytes are read at
/// most once under the 16 MiB cap, and the parsed document goes through
/// [`checked`].
pub(crate) fn read_from_file(file: std::fs::File, display_path: &Path) -> Result<Landings, String> {
    let metadata = file
        .metadata()
        .map_err(|error| format!("stat {}: {error}", display_path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", display_path.display()));
    }
    let mut text = String::new();
    file.take(MAX_LANDINGS_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("read {}: {error}", display_path.display()))?;
    if text.len() as u64 > MAX_LANDINGS_BYTES {
        return Err(format!(
            "{} is larger than {MAX_LANDINGS_BYTES} bytes",
            display_path.display()
        ));
    }
    let landings: Landings = serde_json::from_str(&text)
        .map_err(|error| format!("{}: {error}", display_path.display()))?;
    checked(landings).map_err(|error| format!("{}: {error}", display_path.display()))
}

/// The landings at `path`, checked: this build's schema, and a commit id
/// for the head and for every commit. Production callers read through the
/// pinned release directory with [`read_from_file`]; this path-based wrapper
/// remains for the in-module unit tests.
#[cfg(test)]
pub(crate) fn read(path: &Path) -> Result<Landings, String> {
    let file =
        std::fs::File::open(path).map_err(|error| format!("open {}: {error}", path.display()))?;
    read_from_file(file, path)
}

fn checked(landings: Landings) -> Result<Landings, String> {
    if landings.schema_version != LANDINGS_SCHEMA_VERSION {
        return Err(format!(
            "schema_version {} is not {LANDINGS_SCHEMA_VERSION}",
            landings.schema_version
        ));
    }
    if !is_commit_id(&landings.head) {
        return Err(format!("head {:?} is not a commit id", landings.head));
    }
    if !is_sha256_hex(&landings.registry_sha256) {
        return Err(format!(
            "registry_sha256 {:?} is not a lowercase 64-hex SHA-256 digest",
            landings.registry_sha256
        ));
    }
    for (card, commits) in &landings.cards {
        if let Some(bad) = commits.iter().find(|commit| !is_commit_id(&commit.sha)) {
            return Err(format!("card {card}: {:?} is not a commit id", bad.sha));
        }
    }
    // The deliverables map is the per-card binding the runtime checks
    // against the local mission's active files; its keys must be exactly
    // the cards' keys, one canonical list per card.
    let card_ids: BTreeSet<&str> = landings.cards.keys().map(String::as_str).collect();
    let deliverable_ids: BTreeSet<&str> =
        landings.deliverables.keys().map(String::as_str).collect();
    if card_ids != deliverable_ids {
        let missing: Vec<&str> = card_ids.difference(&deliverable_ids).copied().collect();
        let extra: Vec<&str> = deliverable_ids.difference(&card_ids).copied().collect();
        return Err(format!(
            "deliverables keys do not match cards keys (missing: {missing:?}; extra: {extra:?})"
        ));
    }
    for (card, paths) in &landings.deliverables {
        for path in paths {
            if !is_canonical_relative_path(path) {
                return Err(format!(
                    "card {card}: deliverable {path:?} is not a clean relative repository path"
                ));
            }
        }
        // Strictly sorted and deduplicated: the builder writes the BTreeSet
        // order; a hand-edited or stale file must be refused rather than
        // silently compared under a different canonicalization.
        for pair in paths.windows(2) {
            if pair[0] >= pair[1] {
                return Err(format!(
                    "card {card}: deliverables are not strictly sorted and deduplicated \
                     at {:?} followed by {:?}",
                    pair[0], pair[1]
                ));
            }
        }
    }
    Ok(landings)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use spawn_core::feature_coverage::{
        BoundaryPolicy, FeatureKind, FeatureNode, FeatureProvenance, FeatureRegistry,
        SCHEMA_VERSION,
    };

    use super::{
        LANDINGS_SCHEMA_VERSION, Landings, MainCommit, build, deliverable_files,
        is_canonical_relative_path, is_documentation_path, is_sha256_hex, landings_of,
        normalized_deliverables, parse_log, pull_request_of, read, sha256_hex,
        validate_registry_deliverable_paths,
    };

    fn card(id: &str, kind: FeatureKind, files: &[&str]) -> FeatureNode {
        FeatureNode {
            id: id.to_string(),
            title: id.to_string(),
            kind,
            parent: None,
            summary: String::new(),
            status_note: None,
            files: files.iter().map(|path| (*path).to_string()).collect(),
            relations: Vec::new(),
            provenance: FeatureProvenance::default(),
        }
    }

    fn registry(cards: Vec<FeatureNode>) -> FeatureRegistry {
        FeatureRegistry {
            schema_version: SCHEMA_VERSION,
            initiative_id: "t".to_string(),
            boundary: BoundaryPolicy::default_spawn_boundary(),
            features: cards,
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "spawn-feature-landings-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The test's own `git <args>` in `dir` (no host configuration) with a
    /// fixed clock, so commit times are what the test says: `@<seconds>`,
    /// which git reads as seconds since the epoch however small.
    fn git(dir: &Path, at: i64, args: &[&str]) -> String {
        let date = format!("@{at} +0000");
        let output = spawn_host::test_git_command()
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write(dir: &Path, path: &str, text: &str) {
        let file = dir.join(path);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
        std::fs::write(file, text).expect("write");
    }

    /// A squash merge names its pull request at the end of its subject; a
    /// merge commit names it first. Issues, tasks and stray `#` are none.
    #[test]
    fn a_pull_request_is_read_from_the_subject_github_writes() {
        assert_eq!(pull_request_of("feat(web): Wave 4 (#330)"), Some(330));
        assert_eq!(
            pull_request_of("feat(node): AR-5B contract (Part of #263) (#310)"),
            Some(310)
        );
        assert_eq!(pull_request_of("Merge pull request #82 from a/b"), Some(82));
        assert_eq!(pull_request_of("fix: x (#12)  "), Some(12));
        for none in [
            "Merge Task #598 Rev 0 (herdr_agy_bind_d1): guards",
            "feat: support (Part of #263)",
            "[recoverability] a restore drill (objective 177, task 400)",
            "spawn checkpoint exec_1997",
            "fix (#)",
            "fix (#12a)",
            "fix (#0)",
            "Merge pull request #x from a/b",
        ] {
            assert_eq!(pull_request_of(none), None, "{none}");
        }
    }

    /// A card's deliverable files are its code; its documentation only when
    /// documentation is all it lists. The doc classifier is the exact Rust
    /// counterpart of the packager's anchored jq `is_doc` (`docs/` prefix or
    /// a final segment ending in `.md`/`.txt`): Rust's `Path::extension`
    /// treats a leading dot as part of the file name, so `.md` and
    /// `dir/.md` have no extension while `..md` and `README.md` do.
    ///
    /// Fix A: leading `./` is never stripped. A registry declaring
    /// `./docs/config.json` is refused by
    /// [`validate_registry_deliverable_paths`] before classification or
    /// history scan.
    #[test]
    fn documentation_is_deliverable_only_for_a_card_of_documentation() {
        assert!(is_documentation_path("docs/api.md"));
        assert!(is_documentation_path("docs/feature-map/registry.json"));
        assert!(is_documentation_path("README.md"));
        assert!(is_documentation_path("rsi/notes.txt"));
        assert!(!is_documentation_path("crates/x/src/lib.rs"));
        // Fix B dotfile-extension arrows, exact parity with the jq regex.
        assert!(!is_documentation_path(".md"));
        assert!(!is_documentation_path("dir/.md"));
        assert!(is_documentation_path("..md"));
        assert!(is_documentation_path("README.md"));
        assert!(!is_documentation_path("notes"));
        assert!(!is_documentation_path("a.md.bak"));
        let mixed = vec!["README.md".to_string(), "crates/x/src/lib.rs".to_string()];
        assert_eq!(deliverable_files(&mixed), vec!["crates/x/src/lib.rs"]);
        let docs = vec!["README.md".to_string(), "docs/api.md".to_string()];
        assert_eq!(deliverable_files(&docs), vec!["README.md", "docs/api.md"]);
        assert!(deliverable_files(&[]).is_empty());

        // Leading `./` paths fail the strict grammar as written; the registry
        // validator rejects them (there is no stripping layer anymore).
        assert!(!is_canonical_relative_path("./docs/config.json"));
        assert!(!is_canonical_relative_path("./src/lib.rs"));
        let dot_registry = registry(vec![card(
            "cap-dot",
            FeatureKind::Capability,
            &["./docs/config.json", "./src/lib.rs"],
        )]);
        let error = validate_registry_deliverable_paths(&dot_registry)
            .expect_err("leading ./ declarations are refused");
        assert!(error.contains("canonical"), "{error}");
        assert!(error.contains("./docs/config.json"), "{error}");
    }

    /// The strict segment validator is the Rust half of the 1:1 parity with
    /// `scripts/fleet-build-manifest.sh`'s jq `is_clean_rel_path`: the same
    /// paths accepted and rejected, including control characters. The
    /// producer no longer canonicalizes a leading `./`; such declarations are
    /// rejected exactly as written.
    #[test]
    fn canonical_path_validation_matches_the_packager_segment_rules() {
        for ok in [
            "src/lib.rs",
            "crates/spawn-cli/src/feature_landings.rs",
            "docs/config.json",
            "a",
            "a/b/c",
            "file.with.dots.rs",
            "a..b/c",
            "web/src/trace.ts",
        ] {
            assert!(is_canonical_relative_path(ok), "accepted: {ok:?}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "src/lib.rs/",
            "src//lib.rs",
            "../escape.rs",
            "crates/../x.rs",
            "a/./b.rs",
            ".",
            "..",
            "./foo.rs",
            "././foo.rs",
            "a\\b.rs",
            "C:/foo.rs",
            "c:foo",
            "C:",
            "src/a\tb.rs",
            "src/a\nb.rs",
            "src/a\0b.rs",
            "\u{7f}x",
        ] {
            assert!(!is_canonical_relative_path(bad), "rejected: {bad:?}");
        }
        let bad_registry = registry(vec![
            card("cap-dot", FeatureKind::Capability, &["./src/lib.rs"]),
            card("cap-trail", FeatureKind::Capability, &["src/lib.rs/"]),
            card("cap-double", FeatureKind::Capability, &["src//lib.rs"]),
            card("cap-ctrl", FeatureKind::Capability, &["src/a\tb.rs"]),
        ]);
        let error = validate_registry_deliverable_paths(&bad_registry)
            .expect_err("every raw bad path is refused");
        assert!(error.contains("canonical"), "{error}");

        // A registry carrying leading-`./` declarations is refused as written:
        // Fix A removed the stripping layer on every path.
        let dotslash_registry = registry(vec![card(
            "cap-dot",
            FeatureKind::Capability,
            &["./docs/config.json", "./src/lib.rs"],
        )]);
        let error = validate_registry_deliverable_paths(&dotslash_registry)
            .expect_err("leading ./ is not accepted");
        assert!(error.contains("./docs/config.json"), "{error}");

        // Duplicate feature ids are rejected even when every path is clean
        // and the duplicated cards declare identical deliverables.
        let dup_registry = registry(vec![
            card("cap-dup", FeatureKind::Capability, &["src/a.rs"]),
            card("cap-dup", FeatureKind::Capability, &["src/a.rs"]),
        ]);
        let error = validate_registry_deliverable_paths(&dup_registry)
            .expect_err("duplicate feature ids are refused");
        assert!(error.contains("duplicate feature id"), "{error}");

        // The strict clean registry still passes.
        let good_registry = registry(vec![card(
            "cap-clean",
            FeatureKind::Capability,
            &["docs/config.json", "src/lib.rs"],
        )]);
        validate_registry_deliverable_paths(&good_registry).expect("strict canonical paths pass");
    }

    /// The canonical deliverable set applies the doc rule (code wins), then
    /// sorts and deduplicates the strict canonical paths the registry
    /// validator admits. Leading `./` inputs are rejected at the registry
    /// boundary (see `canonical_path_validation_matches_the_packager_segment_rules`),
    /// not stripped here.
    #[test]
    fn normalized_deliverables_are_canonical_sorted_and_deduped() {
        let mixed = vec![
            "crates/x/src/lib.rs".to_string(),
            "crates/x/src/lib.rs".to_string(),
            "crates/a/src/lib.rs".to_string(),
            "docs/x.md".to_string(),
        ];
        assert_eq!(
            normalized_deliverables(&mixed),
            vec!["crates/a/src/lib.rs", "crates/x/src/lib.rs"]
        );

        let docs_only = vec!["README.md".to_string(), "docs/a.md".to_string()];
        assert_eq!(
            normalized_deliverables(&docs_only),
            vec!["README.md", "docs/a.md"]
        );

        // A docs-only card keeps dotfile-shaped document names; the
        // `.md`-vs-`..md` extension distinction is pinned in the classifier
        // test above.
        let dot_docs_only = vec!["..md".to_string()];
        assert_eq!(
            normalized_deliverables(&dot_docs_only),
            vec!["..md".to_string()]
        );

        assert!(normalized_deliverables(&[]).is_empty());

        assert!(is_sha256_hex(&"0".repeat(64)));
        assert!(is_sha256_hex(
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        ));
        assert!(!is_sha256_hex(&"a".repeat(40)));
        assert!(!is_sha256_hex(&"A".repeat(64)));
        assert!(!is_sha256_hex("not-a-digest"));
        assert_eq!(sha256_hex(b"abc").len(), 64);
    }

    /// `git log -z` output: each header, then its paths (the first one on a
    /// new line), a commit that touched nothing, and the trailing NUL.
    #[test]
    fn the_log_is_parsed_commit_by_commit_with_its_paths() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let text = format!(
            "\x1e{a}\x1f1700000000\x1ffeat: two files (#7)\0\ncrates/x.rs\0docs/x.md\0\
             \x1e{b}\x1f1690000000\x1fempty\0\
             \x1e{c}\x1f1680000000\x1fMerge Task #5 Rev 0\0\nweb/a b.ts\0"
        );
        let log = parse_log(&text).expect("parses");
        assert_eq!(log.len(), 3);
        assert_eq!(
            log[0].commit,
            MainCommit {
                sha: a,
                at_ms: 1_700_000_000_000,
                pr: Some(7)
            }
        );
        assert_eq!(log[0].paths, vec!["crates/x.rs", "docs/x.md"]);
        assert!(log[1].paths.is_empty());
        assert_eq!(log[2].commit.pr, None);
        assert_eq!(log[2].paths, vec!["web/a b.ts"]);
        assert!(parse_log("").expect("empty").is_empty());
        assert!(parse_log("\x1enot-a-sha\x1f1\x1fs\0").is_err());
        assert!(parse_log(&format!("\x1e{}\x1fnoon\x1fs\0", "d".repeat(40))).is_err());
        assert!(parse_log("crates/x.rs\0").is_err());
    }

    /// Through real git: a commit counts for a card when it touched one of
    /// its deliverable files; a merge counts with what it brought onto main
    /// (its diff against the first parent), its branch's own commits do not
    /// (they are not first-parent); a doc beside code does not count, a
    /// documentation card's docs do; newest on main first.
    #[test]
    #[allow(clippy::too_many_lines)] // one real-git history per card, commit by commit with path sets
    fn the_first_parent_history_lands_each_card_by_its_deliverable_files() {
        let dir = TempDir::new("history");
        let repo = &dir.0;
        git(repo, 1_000, &["init", "-q", "-b", "main"]);
        write(repo, "crates/a/src/lib.rs", "a\n");
        write(repo, "README.md", "readme\n");
        git(repo, 1_000, &["add", "-A"]);
        git(repo, 1_000, &["commit", "-q", "-m", "init"]);
        let init = git(repo, 1_000, &["rev-parse", "HEAD"]);
        write(repo, "docs/a.md", "doc of a\n");
        git(repo, 2_000, &["add", "-A"]);
        git(repo, 2_000, &["commit", "-q", "-m", "docs: explain a (#3)"]);
        let docs = git(repo, 2_000, &["rev-parse", "HEAD"]);
        git(repo, 3_000, &["checkout", "-q", "-b", "topic"]);
        write(repo, "web/b.ts", "b\n");
        git(repo, 3_000, &["add", "-A"]);
        git(repo, 3_000, &["commit", "-q", "-m", "topic: b"]);
        let topic = git(repo, 3_000, &["rev-parse", "HEAD"]);
        git(repo, 4_000, &["checkout", "-q", "main"]);
        git(
            repo,
            4_000,
            &[
                "merge",
                "-q",
                "--no-ff",
                "topic",
                "-m",
                "Merge pull request #9 from x/topic",
            ],
        );
        let merge = git(repo, 4_000, &["rev-parse", "HEAD"]);
        git(
            repo,
            5_000,
            &["commit", "-q", "--allow-empty", "-m", "empty"],
        );
        let reg = registry(vec![
            card(
                "cap-a",
                FeatureKind::Capability,
                &["crates/a/src/lib.rs", "docs/a.md"],
            ),
            card("cap-b", FeatureKind::Capability, &["web/b.ts"]),
            card(
                "cap-docs",
                FeatureKind::Capability,
                &["README.md", "docs/a.md"],
            ),
            card("domain-x", FeatureKind::Domain, &[]),
            card(
                "cap-gone",
                FeatureKind::Capability,
                &["crates/never/src/lib.rs"],
            ),
        ]);
        // The release registry file whose exact bytes the landings bind to.
        let reg_path = repo.join("docs/feature-map/registry.json");
        write(
            repo,
            "docs/feature-map/registry.json",
            &serde_json::to_string(&reg).expect("registry json"),
        );
        let reg_bytes = std::fs::read(&reg_path).expect("registry bytes");
        let reg_sha = sha256_hex(&reg_bytes);
        let landings = build(repo, &reg_path, &reg).expect("builds");
        let head = git(repo, 5_000, &["rev-parse", "HEAD"]);
        assert_eq!(landings.head, head);
        assert_eq!(landings.schema_version, LANDINGS_SCHEMA_VERSION);
        assert_eq!(
            landings.registry_sha256, reg_sha,
            "binds exact registry bytes"
        );
        assert_eq!(
            landings.deliverables.get("cap-a"),
            Some(&vec!["crates/a/src/lib.rs".to_string()]),
            "code wins over the beside doc"
        );
        assert_eq!(
            landings.deliverables.get("cap-b"),
            Some(&vec!["web/b.ts".to_string()])
        );
        assert_eq!(
            landings.deliverables.get("cap-docs"),
            Some(&vec!["README.md".to_string(), "docs/a.md".to_string()]),
            "a docs-only card keeps its documents, sorted"
        );
        assert_eq!(landings.deliverables.get("domain-x"), Some(&Vec::new()));
        assert_eq!(
            landings.deliverables.get("cap-gone"),
            Some(&vec!["crates/never/src/lib.rs".to_string()])
        );
        assert_eq!(landings.deliverables.len(), landings.cards.len());
        let shas = |id: &str| -> Vec<String> {
            landings.cards[id]
                .iter()
                .map(|commit| commit.sha.clone())
                .collect()
        };
        assert_eq!(
            shas("cap-a"),
            vec![init.clone()],
            "a doc beside code is no landing"
        );
        assert_eq!(shas("cap-b"), vec![merge.clone()], "the merge, not {topic}");
        assert_eq!(landings.cards["cap-b"][0].pr, Some(9));
        assert_eq!(landings.cards["cap-b"][0].at_ms, 4_000_000);
        assert_eq!(shas("cap-docs"), vec![docs.clone(), init]);
        assert_eq!(landings.cards["cap-docs"][0].pr, Some(3));
        assert!(shas("domain-x").is_empty());
        assert!(shas("cap-gone").is_empty());
        assert_eq!(landings.cards.len(), 5, "every card is listed");
        // The same history and registry build the same file.
        assert_eq!(
            build(repo, &reg_path, &reg).expect("builds again"),
            landings
        );

        // A shallow clone's history is cut short: refused.
        let shallow = TempDir::new("shallow");
        let source = format!("file://{}", repo.display());
        git(
            &shallow.0,
            6_000,
            &["clone", "-q", "--depth", "1", &source, "clone"],
        );
        let error = build(&shallow.0.join("clone"), &reg_path, &reg).expect_err("a shallow clone");
        assert!(error.contains("shallow"), "{error}");
    }

    /// Fix A (R4): a card declaring its file with a leading `./` — the
    /// shape a hand-edited or externally produced registry may carry — is
    /// refused by the producer's strict registry validation BEFORE any git
    /// history scan. There is no stripping/canonicalization layer anymore:
    /// the registry `files` strings must already be the exact paths Git
    /// prints. A clean declaration on the same repository builds and matches
    /// Git's path; trailing-slash and repeated-slash declarations stay
    /// refused with the same rule the reader and jq enforce.
    #[test]
    fn a_dot_slash_declaration_is_rejected_before_the_history_scan() {
        let dir = TempDir::new("dot-slash-history");
        let repo = &dir.0;
        git(repo, 1_000, &["init", "-q", "-b", "main"]);
        write(repo, "src/lib.rs", "a\n");
        git(repo, 1_000, &["add", "-A"]);
        git(repo, 1_000, &["commit", "-q", "-m", "init"]);

        let reg_path = repo.join("registry.json");
        let dot_reg = registry(vec![card(
            "cap-dot",
            FeatureKind::Capability,
            &["./src/lib.rs"],
        )]);
        write(
            repo,
            "registry.json",
            &serde_json::to_string(&dot_reg).expect("registry json"),
        );
        let error =
            build(repo, &reg_path, &dot_reg).expect_err("a leading ./ declaration is refused");
        assert!(error.contains("canonical"), "{error}");
        assert!(error.contains("./src/lib.rs"), "{error}");

        // The strict clean declaration builds and stores Git's exact path.
        let clean_reg = registry(vec![card(
            "cap-dot",
            FeatureKind::Capability,
            &["src/lib.rs"],
        )]);
        let landings = build(repo, &reg_path, &clean_reg).expect("clean declaration builds");
        assert_eq!(
            landings.deliverables.get("cap-dot"),
            Some(&vec!["src/lib.rs".to_string()]),
            "the stored binding is the canonical Git path"
        );

        // A trailing-slash or repeated-slash declaration is refused by the
        // producer before any git scan, with the same rule the reader and jq
        // enforce.
        for bad_files in [vec!["./src/lib.rs/"], vec!["src//lib.rs"]] {
            let bad_reg = registry(vec![card("cap-bad", FeatureKind::Capability, &bad_files)]);
            let error = build(repo, &reg_path, &bad_reg).expect_err("bad declared path refused");
            assert!(error.contains("canonical"), "{error}");
        }
    }

    /// The file is read back as written; another schema, a bad commit id,
    /// a bad registry digest, a key-set mismatch, a non-canonical
    /// deliverable list, an unknown field or a file that is not there is
    /// refused.
    #[test]
    #[allow(clippy::too_many_lines)] // the refused-path table carries the R3 segment-parity cases
    fn the_file_is_read_back_and_checked() {
        let dir = TempDir::new("read");
        let head = "e".repeat(40);
        let reg_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let log = vec![super::LoggedCommit {
            commit: MainCommit {
                sha: "f".repeat(40),
                at_ms: 9,
                pr: None,
            },
            paths: vec!["crates/a/src/lib.rs".to_string()],
        }];
        let reg = registry(vec![card(
            "cap-a",
            FeatureKind::Capability,
            &["crates/a/src/lib.rs"],
        )]);
        let landings = landings_of(&head, &log, &reg, reg_sha);
        let path = dir.0.join("feature-landings.json");
        std::fs::write(&path, serde_json::to_string(&landings).expect("json")).expect("write");
        assert_eq!(read(&path).expect("reads"), landings);

        let mut other: serde_json::Value = serde_json::to_value(&landings).expect("value");
        other["schema_version"] = serde_json::json!(2);
        std::fs::write(&path, other.to_string()).expect("write");
        assert!(
            read(&path)
                .expect_err("schema 2")
                .contains("schema_version 2")
        );

        let mut bad: Landings = landings.clone();
        bad.cards.get_mut("cap-a").expect("card")[0].sha = "HEAD".to_string();
        std::fs::write(&path, serde_json::to_string(&bad).expect("json")).expect("write");
        assert!(
            read(&path)
                .expect_err("bad sha")
                .contains("not a commit id")
        );

        let mut bad_sha: Landings = landings.clone();
        bad_sha.registry_sha256 = "ABC".to_string();
        std::fs::write(&path, serde_json::to_string(&bad_sha).expect("json")).expect("write");
        assert!(
            read(&path)
                .expect_err("bad registry sha")
                .contains("registry_sha256")
        );

        let mut missing_deliverable: Landings = landings.clone();
        missing_deliverable.deliverables.remove("cap-a");
        std::fs::write(
            &path,
            serde_json::to_string(&missing_deliverable).expect("json"),
        )
        .expect("write");
        assert!(
            read(&path)
                .expect_err("missing deliverables key")
                .contains("deliverables keys do not match cards keys")
        );

        let mut unsorted: Landings = landings.clone();
        unsorted.deliverables.insert(
            "cap-a".to_string(),
            vec!["z.rs".to_string(), "a.rs".to_string()],
        );
        std::fs::write(&path, serde_json::to_string(&unsorted).expect("json")).expect("write");
        assert!(
            read(&path)
                .expect_err("unsorted deliverables")
                .contains("strictly sorted and deduplicated")
        );

        let mut duplicated: Landings = landings.clone();
        duplicated.deliverables.insert(
            "cap-a".to_string(),
            vec!["a.rs".to_string(), "a.rs".to_string()],
        );
        std::fs::write(&path, serde_json::to_string(&duplicated).expect("json")).expect("write");
        assert!(
            read(&path)
                .expect_err("duplicated deliverables")
                .contains("strictly sorted")
        );

        for bad_path in [
            "/etc/passwd",
            "../escape.rs",
            "crates/../x.rs",
            "a\\b.rs",
            "",
            // R3 P1#2: the strict segment rules the packager jq enforces.
            "src/lib.rs/",
            "src//lib.rs",
            "C:/foo.rs",
            "c:foo",
            ".",
            "a/./b.rs",
            "./foo.rs",
            // Fix A: control characters are rejected by the Rust predicate and
            // by the jq `[[:cntrl:]]` clause.
            "src/a\tb.rs",
            "src/a\nb.rs",
            "\u{7f}x",
        ] {
            let mut bad_path_list: Landings = landings.clone();
            bad_path_list
                .deliverables
                .insert("cap-a".to_string(), vec![bad_path.to_string()]);
            std::fs::write(&path, serde_json::to_string(&bad_path_list).expect("json"))
                .expect("write");
            let error = read(&path).expect_err(&format!("bad deliverable path {bad_path:?}"));
            assert!(error.contains("clean relative repository path"), "{error}");
        }

        let mut unknown: serde_json::Value = serde_json::to_value(&landings).expect("value");
        unknown["generated_by"] = serde_json::json!("someone");
        std::fs::write(&path, unknown.to_string()).expect("write");
        assert!(read(&path).is_err());

        assert!(read(&dir.0.join("missing.json")).is_err());
    }
}
