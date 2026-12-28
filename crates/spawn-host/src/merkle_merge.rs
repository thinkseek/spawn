//! Pure-Rust three-way Merkle tree merge, single merge-base guard, `.gitattributes` parser,
//! linear-space Myers diff + `diff3` three-way text merge, exact-content rename resolution,
//! conflict prediction, and `CommitV2` merge builder.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::io;
use std::ops::Range;

use spawn_cas::{
    CasError, CommitActor, CommitIntent, CommitObject, CommitOrigin, CommitV2, Digest,
    GIT_POINTER_THRESHOLD, GitOid, MAX_TREE_DEPTH, OnDamage, Tree, TreeEntry, TreeEntryKind,
    empty_tree_digest, sha256_of,
};

use crate::cas_merkle::{
    CasMerkleStore, D6StoreError, has_descendant, has_tombstoned_large_trailer, join_rel,
};
use crate::tree_path::TreePath;
use crate::workspace_rules::{CONFLICT_MARKER_SIZE, LARGE_FILE_TRAILER};

const MAX_GITATTRIBUTES_BYTES: usize = 1 << 20;

struct BoundedSink<'a> {
    out: &'a mut Vec<u8>,
    max: usize,
}

impl io::Write for BoundedSink<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.out.len().saturating_add(data.len()) > self.max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "blob exceeds size cap",
            ));
        }
        self.out.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Errors produced when validating snapshot ancestry for a 3-way D6 merge.
#[derive(Debug)]
pub enum MergeBaseError {
    /// Two snapshots share no common ancestor in the snapshot DAG.
    NoCommonAncestor {
        /// First (ours/main) snapshot digest.
        ours: Digest,
        /// Second (theirs/branch) snapshot digest.
        theirs: Digest,
    },
    /// Criss-cross DAG yielded multiple lowest common ancestors.
    MultipleMergeBases {
        /// First snapshot digest.
        ours: Digest,
        /// Second snapshot digest.
        theirs: Digest,
        /// Lowest common ancestors in canonical digest order.
        bases: Vec<Digest>,
    },
    /// Underlying CAS / snapshot decoding / projection failure.
    Store(D6StoreError),
}

impl fmt::Display for MergeBaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCommonAncestor { ours, theirs } => {
                write!(f, "no common merge-base between {ours} and {theirs}")
            }
            Self::MultipleMergeBases {
                ours,
                theirs,
                bases,
            } => {
                let list = bases
                    .iter()
                    .map(Digest::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "refusing criss-cross merge between {ours} and {theirs}: {} merge-bases ({list})",
                    bases.len()
                )
            }
            Self::Store(err) => write!(f, "{err}"),
        }
    }
}

impl Error for MergeBaseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            _ => None,
        }
    }
}

impl From<D6StoreError> for MergeBaseError {
    fn from(err: D6StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<spawn_cas::CasError> for MergeBaseError {
    fn from(err: spawn_cas::CasError) -> Self {
        Self::Store(D6StoreError::Cas(err))
    }
}

pub(crate) fn find_merge_bases(
    store: &CasMerkleStore,
    ours: &Digest,
    theirs: &Digest,
) -> Result<Vec<Digest>, D6StoreError> {
    let mut parents_cache = HashMap::new();
    let anc_ours = collect_ancestors(store, ours, &mut parents_cache)?;
    let anc_theirs = collect_ancestors(store, theirs, &mut parents_cache)?;
    let common: BTreeSet<Digest> = anc_ours.intersection(&anc_theirs).cloned().collect();
    if common.len() <= 1 {
        return Ok(common.into_iter().collect());
    }
    let mut dominated = BTreeSet::new();
    let mut stack: Vec<Digest> = common
        .iter()
        .filter_map(|c| parents_cache.get(c))
        .flatten()
        .cloned()
        .collect();
    while let Some(node) = stack.pop() {
        if dominated.insert(node.clone())
            && let Some(parents) = parents_cache.get(&node)
        {
            stack.extend(parents.iter().cloned());
        }
    }
    Ok(common.difference(&dominated).cloned().collect())
}

fn collect_ancestors(
    store: &CasMerkleStore,
    start: &Digest,
    parents_cache: &mut HashMap<Digest, Vec<Digest>>,
) -> Result<BTreeSet<Digest>, D6StoreError> {
    let mut seen = BTreeSet::from([start.clone()]);
    let mut queue = VecDeque::from([start.clone()]);
    while let Some(id) = queue.pop_front() {
        let parents = if let Some(cached) = parents_cache.get(&id) {
            cached.clone()
        } else {
            let p = store.cas().get_commit_object(&id)?.parents().to_vec();
            parents_cache.insert(id, p.clone());
            p
        };
        for p in parents {
            if seen.insert(p.clone()) {
                queue.push_back(p);
            }
        }
    }
    Ok(seen)
}

/// Discover merge-bases for `(ours, theirs)` and fail closed unless strictly one LCA exists.
pub fn find_single_merge_base(
    store: &CasMerkleStore,
    ours: &Digest,
    theirs: &Digest,
) -> Result<Digest, MergeBaseError> {
    let mut bases = find_merge_bases(store, ours, theirs)?;
    bases.sort();
    bases.dedup();
    match bases.as_slice() {
        [] => Err(MergeBaseError::NoCommonAncestor {
            ours: ours.clone(),
            theirs: theirs.clone(),
        }),
        [single] => Ok(single.clone()),
        _ => Err(MergeBaseError::MultipleMergeBases {
            ours: ours.clone(),
            theirs: theirs.clone(),
            bases,
        }),
    }
}

/// Merge driver resolved from `.gitattributes` for a file path.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MergeDriver {
    /// Standard 3-way line merge (`diff3` conflict markers on overlap).
    #[default]
    Text,
    /// Binary file (`-merge`, `merge=binary`, or `binary` attribute).
    Binary,
    /// Union 3-way merge (`merge=union`).
    Union,
    /// External custom driver unsupported in pure-Rust CAS merge (fail-closed).
    Custom(String),
}

/// Resolved `.gitattributes` settings governing three-way merge for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAttributes {
    /// Selected merge driver.
    pub merge: MergeDriver,
    /// Conflict marker length (`conflict-marker-size`, default `7`).
    pub conflict_marker_size: usize,
}

impl Default for PathAttributes {
    fn default() -> Self {
        Self {
            merge: MergeDriver::Text,
            conflict_marker_size: CONFLICT_MARKER_SIZE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttrState {
    Set,
    Unset,
    Unspecified,
    Value(String),
}

#[derive(Debug, Clone)]
struct AttrRule {
    anchored: bool,
    segments: Vec<Vec<u8>>,
    assignments: Vec<(String, AttrState)>,
}

#[derive(Debug, Clone)]
struct AttrLayer {
    base_dir: Vec<u8>,
    rules: Vec<AttrRule>,
}

/// Stacked `.gitattributes` evaluator supporting `[attr]<macro>` definitions,
/// built-in `binary` macro, quoted patterns, and directory-scoped precedence.
#[derive(Debug, Clone, Default)]
pub struct GitAttributes {
    macros: HashMap<String, Vec<(String, AttrState)>>,
    layers: Vec<AttrLayer>,
    override_layers: Vec<AttrLayer>,
}

impl GitAttributes {
    /// Parse a single root-level `.gitattributes` text together with optional override lines.
    pub fn from_root_str(
        root_attributes: &str,
        extra_attributes: &[String],
    ) -> Result<Self, D6StoreError> {
        let mut attrs = Self::default();
        if !root_attributes.is_empty() {
            attrs.push_dir_bytes(b"", root_attributes.as_bytes())?;
        }
        attrs.set_override_lines(extra_attributes)?;
        Ok(attrs)
    }

    fn set_override_lines(&mut self, lines: &[String]) -> Result<(), D6StoreError> {
        if !lines.is_empty() {
            let layer = self.parse_layer(b"", lines.join("\n").as_bytes(), true)?;
            self.override_layers.push(layer);
        }
        Ok(())
    }

    fn push_dir_bytes(&mut self, base_dir: &[u8], bytes: &[u8]) -> Result<(), D6StoreError> {
        let layer = self.parse_layer(base_dir, bytes, base_dir.is_empty())?;
        self.layers.push(layer);
        Ok(())
    }

    fn parse_layer(
        &mut self,
        base_dir: &[u8],
        bytes: &[u8],
        allow_macros: bool,
    ) -> Result<AttrLayer, D6StoreError> {
        let mut rules = Vec::new();
        for raw_line in bytes.split(|&b| b == b'\n') {
            let line = raw_line
                .strip_suffix(b"\r")
                .unwrap_or(raw_line)
                .trim_ascii_start();
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let Some((raw_pat, rest)) = parse_attr_pattern(line)? else {
                continue;
            };
            let text = std::str::from_utf8(rest)
                .map_err(|_| D6StoreError::InvalidInput("non-utf8 attribute tokens".into()))?;
            let assignments: Vec<_> = text
                .split_ascii_whitespace()
                .map(parse_attr_token)
                .collect();
            if assignments.is_empty() {
                continue;
            }
            if allow_macros && let Some(macro_name) = raw_pat.strip_prefix(b"[attr]") {
                let name = String::from_utf8(macro_name.to_vec()).map_err(|_| {
                    D6StoreError::InvalidInput("non-utf8 gitattributes macro name".into())
                })?;
                if !name.is_empty() {
                    self.macros.insert(name, assignments);
                }
                continue;
            }
            if raw_pat.starts_with(b"!") || raw_pat.ends_with(b"/") {
                continue;
            }
            let pat = match raw_pat.strip_prefix(b"\\!") {
                Some(escaped) => [b"!".as_slice(), escaped].concat(),
                None => raw_pat,
            };
            let (pat, anchored) = match pat.strip_prefix(b"/") {
                Some(stripped) => (stripped, true),
                None => (pat.as_slice(), pat.contains(&b'/')),
            };
            if !pat.is_empty() {
                rules.push(AttrRule {
                    anchored,
                    segments: pat.split(|&b| b == b'/').map(<[u8]>::to_vec).collect(),
                    assignments,
                });
            }
        }
        Ok(AttrLayer {
            base_dir: base_dir.to_vec(),
            rules,
        })
    }

    /// Resolve merged `.gitattributes` properties for `rel_path`.
    pub fn resolve_path(&self, rel_path: &[u8]) -> PathAttributes {
        let mut raw = HashMap::new();
        for layer in self.layers.iter().chain(&self.override_layers) {
            let scoped = if layer.base_dir.is_empty() {
                rel_path
            } else if let Some(rest) = rel_path
                .strip_prefix(layer.base_dir.as_slice())
                .and_then(|after| after.strip_prefix(b"/"))
            {
                rest
            } else {
                continue;
            };
            for rule in &layer.rules {
                if rule.matches(scoped) {
                    for (name, state) in &rule.assignments {
                        self.apply_assignment(name, state, &mut raw, 0);
                    }
                }
            }
        }
        let mut out = PathAttributes::default();
        if let Some(state) = raw.get("merge") {
            out.merge = match state {
                AttrState::Unset => MergeDriver::Binary,
                AttrState::Set | AttrState::Unspecified => MergeDriver::Text,
                AttrState::Value(v) => match v.as_str() {
                    "text" => MergeDriver::Text,
                    "binary" => MergeDriver::Binary,
                    "union" => MergeDriver::Union,
                    other => MergeDriver::Custom(other.to_string()),
                },
            };
        }
        if let Some(AttrState::Value(val)) = raw.get("conflict-marker-size")
            && let Ok(n) = val.parse::<usize>()
            && (1..=1024).contains(&n)
        {
            out.conflict_marker_size = n;
        }
        out
    }

    fn apply_assignment(
        &self,
        name: &str,
        state: &AttrState,
        raw: &mut HashMap<String, AttrState>,
        depth: usize,
    ) {
        if depth > 8 {
            return;
        }
        raw.insert(name.to_string(), state.clone());
        if name == "binary" {
            let expanded = match state {
                AttrState::Set => Some(AttrState::Unset),
                AttrState::Unset => Some(AttrState::Set),
                AttrState::Unspecified => Some(AttrState::Unspecified),
                AttrState::Value(_) => None,
            };
            if let Some(sub) = expanded {
                for key in ["diff", "merge", "text"] {
                    self.apply_assignment(key, &sub, raw, depth + 1);
                }
                return;
            }
        }
        if let Some(expanded) = self.macros.get(name) {
            for (sub_name, sub_state) in expanded {
                let effective = match state {
                    AttrState::Set | AttrState::Value(_) => sub_state.clone(),
                    AttrState::Unset => match sub_state {
                        AttrState::Set => AttrState::Unset,
                        AttrState::Unset => AttrState::Set,
                        other => other.clone(),
                    },
                    AttrState::Unspecified => AttrState::Unspecified,
                };
                self.apply_assignment(sub_name, &effective, raw, depth + 1);
            }
        }
    }
}

impl AttrRule {
    fn matches(&self, scoped_rel: &[u8]) -> bool {
        if !self.anchored && self.segments.len() == 1 {
            let base = scoped_rel
                .rsplit(|&b| b == b'/')
                .next()
                .unwrap_or(scoped_rel);
            return match_glob_segment(&self.segments[0], base);
        }
        match_glob_segments(&self.segments, scoped_rel.split(|&b| b == b'/'))
    }
}

type ParsedAttrPattern<'a> = (Vec<u8>, &'a [u8]);

fn parse_attr_pattern(line: &[u8]) -> Result<Option<ParsedAttrPattern<'_>>, D6StoreError> {
    if line.is_empty() {
        return Ok(None);
    }
    let mut pat = Vec::new();
    let quoted = line[0] == b'"';
    let mut i = usize::from(quoted);
    while i < line.len() {
        match line[i] {
            b'"' if quoted => return Ok(Some((pat, &line[i + 1..]))),
            b' ' | b'\t' if !quoted => return Ok(Some((pat, &line[i..]))),
            b'\\' if quoted && i + 1 >= line.len() => {
                return Err(D6StoreError::InvalidInput(
                    "dangling escape in .gitattributes pattern".into(),
                ));
            }
            b'\\' if i + 1 < line.len() => {
                let next = line[i + 1];
                pat.push(if quoted {
                    match next {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        other => other,
                    }
                } else {
                    next
                });
                i += 2;
            }
            b => {
                pat.push(b);
                i += 1;
            }
        }
    }
    if quoted {
        return Err(D6StoreError::InvalidInput(
            "unclosed quote in .gitattributes pattern".into(),
        ));
    }
    Ok(Some((pat, &[])))
}

fn parse_attr_token(tok: &str) -> (String, AttrState) {
    if let Some(rest) = tok.strip_prefix('-') {
        (rest.to_string(), AttrState::Unset)
    } else if let Some(rest) = tok.strip_prefix('!') {
        (rest.to_string(), AttrState::Unspecified)
    } else if let Some((name, val)) = tok.split_once('=') {
        (name.to_string(), AttrState::Value(val.to_string()))
    } else {
        (tok.to_string(), AttrState::Set)
    }
}

const MAX_GLOB_PATTERN_SEGMENTS: usize = 64;
const MAX_GLOB_PATH_SEGMENTS: usize = 256;

pub(crate) fn match_glob_segments<'a, I>(pat: &[Vec<u8>], path: I) -> bool
where
    I: Iterator<Item = &'a [u8]> + Clone,
{
    if pat.len() > MAX_GLOB_PATTERN_SEGMENTS {
        return false;
    }
    let mut segments = Vec::new();
    for segment in path {
        if segments.len() >= MAX_GLOB_PATH_SEGMENTS {
            return false;
        }
        segments.push(segment);
    }
    let n = segments.len();
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for (idx, pattern_segment) in pat.iter().enumerate() {
        let mut next = vec![false; n + 1];
        if pattern_segment.as_slice() == b"**" {
            let mut any = false;
            if idx + 1 == pat.len() {
                for (j, slot) in next.iter_mut().enumerate().skip(1) {
                    any |= dp[j - 1];
                    *slot = any;
                }
            } else {
                for (j, slot) in next.iter_mut().enumerate() {
                    any |= dp[j];
                    *slot = any;
                }
            }
        } else {
            for j in 1..=n {
                next[j] = dp[j - 1] && match_glob_segment(pattern_segment, segments[j - 1]);
            }
        }
        dp = next;
    }
    dp[n]
}

pub(crate) fn match_glob_segment(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti, mut wild, mut bt) = (0, 0, None, 0);
    while ti < text.len() {
        if pat.get(pi) == Some(&b'*') {
            wild = Some(pi);
            pi += 1;
            bt = ti;
        } else if let Some(next_pi) = match_glob_token(pat, pi, text[ti]) {
            pi = next_pi;
            ti += 1;
        } else if let Some(sp) = wild {
            pi = sp + 1;
            bt += 1;
            ti = bt;
        } else {
            return false;
        }
    }
    while pat.get(pi) == Some(&b'*') {
        pi += 1;
    }
    pi == pat.len()
}

fn match_glob_token(pat: &[u8], pi: usize, ch: u8) -> Option<usize> {
    match *pat.get(pi)? {
        b'?' => Some(pi + 1),
        b'\\' => (pat.get(pi + 1) == Some(&ch)).then_some(pi + 2),
        b'[' => match_glob_char_class(pat, pi, ch),
        other => (other == ch).then_some(pi + 1),
    }
}

fn match_glob_char_class(pat: &[u8], start: usize, ch: u8) -> Option<usize> {
    let mut i = start + 1;
    let negated = pat.get(i).is_some_and(|b| matches!(b, b'!' | b'^'));
    i += usize::from(negated);
    let (mut hit, mut first) = (false, true);
    while i < pat.len() {
        if pat[i] == b']' && !first {
            return (hit != negated).then_some(i + 1);
        }
        first = false;
        let lo = pat[i];
        if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
            hit |= lo <= ch && ch <= pat[i + 2];
            i += 3;
        } else {
            hit |= ch == lo;
            i += 1;
        }
    }
    None
}

/// Labels written onto `diff3` conflict markers. Empty strings omit labels.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConflictLabels {
    /// First side label (mainline / ours).
    pub ours: String,
    /// Common ancestor label (base).
    pub base: String,
    /// Second side label (branch / theirs).
    pub theirs: String,
}

/// Result of three-way text merge over one file's raw bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextMergeResult {
    /// Merged byte output (contains `diff3` markers iff `conflicted == true`).
    pub bytes: Vec<u8>,
    /// Whether any overlapping/divergent conflict occurred.
    pub conflicted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EditHunk {
    a_start: usize,
    a_end: usize,
    b_start: usize,
    b_end: usize,
}

/// Whether `bytes` contains NUL within Git's standard 8000-byte probe window.
pub fn is_binary_buffer(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

fn next_hunk_cluster(
    edits_ours: &[EditHunk],
    edits_theirs: &[EditHunk],
    oi: &mut usize,
    ti: &mut usize,
) -> Option<(usize, usize, Range<usize>, Range<usize>)> {
    let start = match (edits_ours.get(*oi), edits_theirs.get(*ti)) {
        (Some(a), Some(b)) => a.a_start.min(b.a_start),
        (Some(a), None) => a.a_start,
        (None, Some(b)) => b.a_start,
        (None, None) => return None,
    };
    let (oi_start, ti_start) = (*oi, *ti);
    let mut end = start;
    loop {
        let mut progressed = false;
        for (edits, idx) in [(edits_ours, &mut *oi), (edits_theirs, &mut *ti)] {
            if let Some(e) = edits.get(*idx)
                && e.a_start <= end
            {
                end = end.max(e.a_end);
                *idx += 1;
                progressed = true;
            }
        }
        if !progressed {
            return Some((start, end, oi_start..*oi, ti_start..*ti));
        }
    }
}

/// Pure-Rust deterministic three-way line merge producing exact `diff3` markers.
pub fn merge_text_3way(
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    driver: &MergeDriver,
    marker_size: usize,
    labels: &ConflictLabels,
) -> TextMergeResult {
    fn split_lines(b: &[u8]) -> Vec<&[u8]> {
        b.split_inclusive(|&c| c == b'\n').collect()
    }
    fn intern_seq<'a>(seq: &[&'a [u8]], intern: &mut HashMap<&'a [u8], u32>) -> Vec<u32> {
        seq.iter()
            .map(|&line| {
                let next_id = u32::try_from(intern.len()).expect("line count fits u32");
                *intern.entry(line).or_insert(next_id)
            })
            .collect()
    }
    if ours == theirs || base == theirs {
        return TextMergeResult {
            bytes: ours.to_vec(),
            conflicted: false,
        };
    }
    if base == ours {
        return TextMergeResult {
            bytes: theirs.to_vec(),
            conflicted: false,
        };
    }
    let (base_lines, ours_lines, theirs_lines) =
        (split_lines(base), split_lines(ours), split_lines(theirs));
    let mut intern: HashMap<&[u8], u32> = HashMap::with_capacity(base_lines.len() + 64);
    let base_ids = intern_seq(&base_lines, &mut intern);
    let edits_ours = myers_diff_hunks(&base_ids, &intern_seq(&ours_lines, &mut intern));
    let edits_theirs = myers_diff_hunks(&base_ids, &intern_seq(&theirs_lines, &mut intern));

    let marker_len = marker_size.clamp(1, 1024);
    let mut out = Vec::with_capacity(ours.len().max(theirs.len()) + 64);
    let (mut conflicted, mut oi, mut ti, mut base_pos) = (false, 0, 0, 0);

    while let Some((start, end, oi_range, ti_range)) =
        next_hunk_cluster(&edits_ours, &edits_theirs, &mut oi, &mut ti)
    {
        for &l in &base_lines[base_pos..start] {
            out.extend_from_slice(l);
        }
        let ours_chunk = reconstruct_side(
            &base_lines,
            &ours_lines,
            start..end,
            &edits_ours[oi_range.clone()],
        );
        let theirs_chunk = reconstruct_side(
            &base_lines,
            &theirs_lines,
            start..end,
            &edits_theirs[ti_range.clone()],
        );
        if oi_range.is_empty() {
            for l in &theirs_chunk {
                out.extend_from_slice(l);
            }
        } else if ti_range.is_empty() || ours_chunk == theirs_chunk {
            for l in &ours_chunk {
                out.extend_from_slice(l);
            }
        } else if *driver == MergeDriver::Union {
            for l in ours_chunk.iter().chain(&theirs_chunk) {
                out.extend_from_slice(l);
            }
        } else {
            conflicted = true;
            emit_diff3_conflict(
                &mut out,
                marker_len,
                labels,
                &ours_chunk,
                &base_lines[start..end],
                &theirs_chunk,
            );
        }
        base_pos = end;
    }
    for &l in &base_lines[base_pos..] {
        out.extend_from_slice(l);
    }
    TextMergeResult {
        bytes: out,
        conflicted,
    }
}

fn reconstruct_side<'a>(
    base_lines: &[&'a [u8]],
    side_lines: &[&'a [u8]],
    span: Range<usize>,
    hunks: &[EditHunk],
) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut cursor = span.start;
    for h in hunks {
        if h.a_start > cursor {
            out.extend_from_slice(&base_lines[cursor..h.a_start]);
        }
        out.extend_from_slice(&side_lines[h.b_start..h.b_end]);
        cursor = h.a_end;
    }
    if span.end > cursor {
        out.extend_from_slice(&base_lines[cursor..span.end]);
    }
    out
}

fn emit_diff3_conflict(
    out: &mut Vec<u8>,
    marker_len: usize,
    labels: &ConflictLabels,
    ours_lines: &[&[u8]],
    base_lines: &[&[u8]],
    theirs_lines: &[&[u8]],
) {
    let marker = |out: &mut Vec<u8>, ch: u8, label: &str| {
        out.resize(out.len() + marker_len, ch);
        if !label.is_empty() {
            out.push(b' ');
            out.extend_from_slice(label.as_bytes());
        }
        out.push(b'\n');
    };
    let section = |out: &mut Vec<u8>, lines: &[&[u8]]| {
        if !lines.is_empty() {
            for l in lines {
                out.extend_from_slice(l);
            }
            if out.last() != Some(&b'\n') {
                out.push(b'\n');
            }
        }
    };
    for (ch, label, lines) in [
        (b'<', labels.ours.as_str(), ours_lines),
        (b'|', labels.base.as_str(), base_lines),
        (b'=', "", theirs_lines),
    ] {
        marker(out, ch, label);
        section(out, lines);
    }
    marker(out, b'>', &labels.theirs);
}

fn myers_diff_hunks(a: &[u32], b: &[u32]) -> Vec<EditHunk> {
    let mut raw = Vec::new();
    myers_recurse(a, b, 0, a.len(), 0, b.len(), &mut raw);
    let mut hunks = coalesce_touching(raw);
    loop {
        let prev_len = hunks.len();
        shift_pure_hunks(a, b, &mut hunks, true);
        hunks = coalesce_touching(hunks);
        shift_pure_hunks(a, b, &mut hunks, false);
        hunks = coalesce_touching(hunks);
        if hunks.len() >= prev_len {
            return hunks;
        }
    }
}

fn myers_recurse(
    a: &[u32],
    b: &[u32],
    mut a_lo: usize,
    mut a_hi: usize,
    mut b_lo: usize,
    mut b_hi: usize,
    out: &mut Vec<EditHunk>,
) {
    while a_lo < a_hi && b_lo < b_hi && a[a_lo] == b[b_lo] {
        a_lo += 1;
        b_lo += 1;
    }
    while a_hi > a_lo && b_hi > b_lo && a[a_hi - 1] == b[b_hi - 1] {
        a_hi -= 1;
        b_hi -= 1;
    }
    let (n, m) = (a_hi - a_lo, b_hi - b_lo);
    if n == 0 || m == 0 {
        if n > 0 || m > 0 {
            out.push(EditHunk {
                a_start: a_lo,
                a_end: a_hi,
                b_start: b_lo,
                b_end: b_hi,
            });
        }
        return;
    }
    let (x0, y0, x1, y1) = find_middle_snake(&a[a_lo..a_hi], &b[b_lo..b_hi]);
    myers_recurse(a, b, a_lo, a_lo + x0, b_lo, b_lo + y0, out);
    myers_recurse(a, b, a_lo + x1, a_hi, b_lo + y1, b_hi, out);
}

#[expect(clippy::cast_sign_loss)]
fn step_myers_diag(
    v: &mut [isize],
    k: isize,
    diag: isize,
    offset: isize,
    len_lhs: usize,
    len_rhs: usize,
    eq: impl Fn(usize, usize) -> bool,
) -> (isize, isize, isize, isize) {
    let idx = (k + offset) as usize;
    let down = k == -diag || (k != diag && v[idx - 1] < v[idx + 1]);
    let mut x = if down { v[idx + 1] } else { v[idx - 1] + 1 };
    let mut y = x - k;
    let (sx, sy) = (x, y);
    while x >= 0
        && y >= 0
        && (x as usize) < len_lhs
        && (y as usize) < len_rhs
        && eq(x as usize, y as usize)
    {
        x += 1;
        y += 1;
    }
    v[idx] = x;
    (sx, sy, x, y)
}

#[expect(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
fn find_middle_snake(lhs: &[u32], rhs: &[u32]) -> (usize, usize, usize, usize) {
    let (len_lhs, len_rhs) = (lhs.len(), rhs.len());
    let (li, ri) = (len_lhs as isize, len_rhs as isize);
    let delta = li - ri;
    let odd = (delta & 1) != 0;
    let max_d = (len_lhs + len_rhs).div_ceil(2);
    let offset = (max_d + 2) as isize;
    let (mut vf, mut vb) = (vec![0_isize; max_d * 2 + 5], vec![0_isize; max_d * 2 + 5]);
    let clamp = |x: isize, y: isize, u: isize, v: isize| {
        (
            x.clamp(0, li) as usize,
            y.clamp(0, ri) as usize,
            u.clamp(0, li) as usize,
            v.clamp(0, ri) as usize,
        )
    };
    for step in 1..=max_d {
        let diag = step as isize;
        let mut k = -diag;
        while k <= diag {
            let (sx, sy, x, y) =
                step_myers_diag(&mut vf, k, diag, offset, len_lhs, len_rhs, |a, b| {
                    lhs[a] == rhs[b]
                });
            let bk = delta - k;
            if odd && bk >= -(diag - 1) && bk < diag && x >= li - vb[(bk + offset) as usize] {
                return clamp(sx, sy, x, y);
            }
            k += 2;
        }
        let mut k = -diag;
        while k <= diag {
            let (su, sv, rx, ry) =
                step_myers_diag(&mut vb, k, diag, offset, len_lhs, len_rhs, |a, b| {
                    lhs[len_lhs - 1 - a] == rhs[len_rhs - 1 - b]
                });
            let fk = delta - k;
            if !odd && fk >= -diag && fk <= diag && vf[(fk + offset) as usize] >= li - rx {
                return clamp(li - rx, ri - ry, li - su, ri - sv);
            }
            k += 2;
        }
    }
    (0, 0, len_lhs, len_rhs)
}

fn shift_pure_hunks(a: &[u32], b: &[u32], hunks: &mut [EditHunk], up: bool) {
    let n = hunks.len();
    for step in 0..n {
        let idx = if up { step } else { n - 1 - step };
        let (a_lim, b_lim) = if up {
            if idx == 0 {
                (0, 0)
            } else {
                (hunks[idx - 1].a_end, hunks[idx - 1].b_end)
            }
        } else {
            hunks
                .get(idx + 1)
                .map_or((a.len(), b.len()), |nx| (nx.a_start, nx.b_start))
        };
        let h = &mut hunks[idx];
        let pure_ins = h.a_start == h.a_end && h.b_start < h.b_end;
        let pure_del = h.b_start == h.b_end && h.a_start < h.a_end;
        while if up {
            h.a_start > a_lim
                && h.b_start > b_lim
                && ((pure_ins && a[h.a_start - 1] == b[h.b_end - 1])
                    || (pure_del && a[h.a_start - 1] == a[h.a_end - 1]))
        } else {
            h.a_end < a_lim
                && h.b_end < b_lim
                && ((pure_ins && a[h.a_end] == b[h.b_start])
                    || (pure_del && a[h.a_start] == a[h.a_end]))
        } {
            let delta = if up { usize::MAX } else { 1 };
            h.a_start = h.a_start.wrapping_add(delta);
            h.a_end = h.a_end.wrapping_add(delta);
            h.b_start = h.b_start.wrapping_add(delta);
            h.b_end = h.b_end.wrapping_add(delta);
        }
    }
}

fn coalesce_touching(raw: Vec<EditHunk>) -> Vec<EditHunk> {
    let mut out: Vec<EditHunk> = Vec::with_capacity(raw.len());
    for h in raw {
        if let Some(last) = out.last_mut()
            && last.a_end >= h.a_start
            && last.b_end >= h.b_start
        {
            last.a_end = last.a_end.max(h.a_end);
            last.b_end = last.b_end.max(h.b_end);
        } else {
            out.push(h);
        }
    }
    out
}

/// Options configuring `merge_trees` / `merge_snapshots`.
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    /// Explicit conflict markers (`ours`, `base`, `theirs`).
    pub labels: ConflictLabels,
    /// Optional attribute override lines applied after `.gitattributes` inside `main_tree`.
    pub extra_attributes: Vec<String>,
}

/// Classification of one unresolved 3-way Merkle merge conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictKind {
    /// Overlapping content edits rendered with `diff3` conflict markers.
    Content,
    /// Divergent additions at a new path (`add/add`).
    AddAdd,
    /// One side modified a path while the other deleted it.
    ModifyDelete,
    /// Conflicting binary files (`binary`, `-merge`, `> 100 MiB`, or NUL bytes).
    Binary,
    /// Incompatible mode edits on a new path (`0644` vs `0755`).
    ModeConflict,
    /// Divergent edits to a symlink (`120000`) or symlink vs regular file.
    Symlink,
    /// Divergent edits to a submodule gitlink (`160000`) or gitlink vs file.
    Gitlink,
    /// Directory vs file (`dir <-> leaf`) structural collision.
    DirectoryFile,
    /// Conflicting renames (`1to2` split or `2to1` target collision).
    RenameRename,
    /// Exact rename destination collided with an independent add on the other branch.
    RenameAdd,
    /// Custom `.gitattributes` merge driver unsupported in pure-Rust CAS merge.
    UnsupportedMergeDriver(String),
}

/// Conflict record surfaced by [`merge_trees`] and [`merge_snapshots`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflict {
    /// Path in the merged tree where the conflict occurred.
    pub path: TreePath,
    /// Conflict classification.
    pub kind: ConflictKind,
    /// Diagnostic explanation.
    pub detail: String,
}

/// Summary returned by [`merge_trees`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeReport {
    /// Canonical `spawn-tree-v1` root digest.
    pub tree: Digest,
    /// Deterministic 40-hex projected Git tree OID for `tree`.
    pub tree_git_oid: GitOid,
    /// All unresolved conflicts (empty when merge succeeded cleanly).
    pub conflicts: Vec<MergeConflict>,
    /// Number of subtrees skipped in `O(1)`.
    pub subtrees_reused: usize,
    /// Number of exact-content renames resolved cleanly during Pass 2.
    pub exact_renames_applied: usize,
}

impl MergeReport {
    /// Whether the three-way merge completed with zero conflicts.
    pub const fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

fn trivial_merge<'a>(
    base_tree: &Digest,
    main_tree: &'a Digest,
    branch_tree: &'a Digest,
) -> Option<&'a Digest> {
    if main_tree == branch_tree || base_tree == branch_tree {
        Some(main_tree)
    } else if base_tree == main_tree {
        Some(branch_tree)
    } else {
        None
    }
}

/// Three-way merge of canonical `spawn-tree-v1` trees.
pub fn merge_trees(
    store: &CasMerkleStore,
    base_tree: &Digest,
    main_tree: &Digest,
    branch_tree: &Digest,
    options: &MergeOptions,
) -> Result<MergeReport, D6StoreError> {
    if let Some(root) = trivial_merge(base_tree, main_tree, branch_tree) {
        return fast_path_report(store, root);
    }
    let (tree, conflicts, subtrees_reused, exact_renames_applied) = merge_three_way(
        store,
        base_tree,
        main_tree,
        branch_tree,
        options,
        LabelSource::Explicit(&options.labels),
        MergeOutput::Store,
    )?;
    Ok(MergeReport {
        tree_git_oid: store.project_tree_oid(&tree)?,
        tree,
        conflicts,
        subtrees_reused,
        exact_renames_applied,
    })
}

/// Predict conflicts [`merge_trees`] would report without writing to the store.
pub fn predict_conflicts(
    store: &CasMerkleStore,
    base_tree: &Digest,
    main_tree: &Digest,
    branch_tree: &Digest,
    options: &MergeOptions,
) -> Result<Vec<MergeConflict>, D6StoreError> {
    if trivial_merge(base_tree, main_tree, branch_tree).is_some() {
        return Ok(Vec::new());
    }
    Ok(merge_three_way(
        store,
        base_tree,
        main_tree,
        branch_tree,
        options,
        LabelSource::Explicit(&options.labels),
        MergeOutput::Memory(HashMap::new()),
    )?
    .1)
}

fn merge_three_way(
    store: &CasMerkleStore,
    base_tree: &Digest,
    main_tree: &Digest,
    branch_tree: &Digest,
    options: &MergeOptions,
    labels: LabelSource<'_>,
    output: MergeOutput,
) -> Result<(Digest, Vec<MergeConflict>, usize, usize), D6StoreError> {
    let mut attrs = GitAttributes::default();
    attrs.set_override_lines(&options.extra_attributes)?;
    let mut ctx = TreeMergeCtx {
        store,
        output,
        attrs: &mut attrs,
        labels,
        conflicts: Vec::new(),
        subtrees_reused: 0,
        rename_triggers: Vec::new(),
    };
    let merged_opt =
        ctx.merge_dir_nodes(b"", Some(base_tree), Some(main_tree), Some(branch_tree), 0)?;
    let mut output = ctx.output;
    let mut tree = match merged_opt {
        Some(d) => d,
        None => output.empty_tree(store)?,
    };
    let (mut subtrees_reused, mut conflicts, mut exact_renames_applied) =
        (ctx.subtrees_reused, ctx.conflicts, 0_usize);
    if !ctx.rename_triggers.is_empty() {
        let (ren_tree, applied, extra_reused) = resolve_renames(
            store,
            &mut output,
            [base_tree, main_tree, branch_tree, &tree],
            &ctx.rename_triggers,
            &mut conflicts,
        )?;
        tree = ren_tree;
        exact_renames_applied = applied;
        if applied > 0 {
            subtrees_reused += extra_reused;
        }
    }
    conflicts.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    Ok((tree, conflicts, subtrees_reused, exact_renames_applied))
}

fn fast_path_report(store: &CasMerkleStore, root: &Digest) -> Result<MergeReport, D6StoreError> {
    let ensured = if *root == empty_tree_digest() && !store.cas().has(root) {
        store.cas().put_empty_tree()?
    } else {
        root.clone()
    };
    Ok(MergeReport {
        tree_git_oid: store.project_tree_oid(&ensured)?,
        tree: ensured,
        conflicts: Vec::new(),
        subtrees_reused: 1,
        exact_renames_applied: 0,
    })
}

/// End-to-end 3-way snapshot merge obeying the single merge-base guard.
pub fn merge_snapshots(
    store: &CasMerkleStore,
    main_snapshot: &Digest,
    branch_snapshot: &Digest,
    options: Option<MergeOptions>,
) -> Result<(Digest, MergeReport), MergeBaseError> {
    let base_snapshot = find_single_merge_base(store, main_snapshot, branch_snapshot)?;
    let base_obj = store.cas().get_commit_object(&base_snapshot)?;
    let main_obj = store.cas().get_commit_object(main_snapshot)?;
    let branch_obj = store.cas().get_commit_object(branch_snapshot)?;
    if let Some(opts) = options {
        return Ok((
            base_snapshot,
            merge_trees(
                store,
                base_obj.tree(),
                main_obj.tree(),
                branch_obj.tree(),
                &opts,
            )?,
        ));
    }
    if let Some(root) = trivial_merge(base_obj.tree(), main_obj.tree(), branch_obj.tree()) {
        return Ok((base_snapshot, fast_path_report(store, root)?));
    }
    let default_opts = MergeOptions::default();
    let (tree, conflicts, subtrees_reused, exact_renames_applied) = merge_three_way(
        store,
        base_obj.tree(),
        main_obj.tree(),
        branch_obj.tree(),
        &default_opts,
        LabelSource::Lazy {
            base_snapshot: &base_snapshot,
            main_snapshot,
            branch_snapshot,
            resolved: None,
        },
        MergeOutput::Store,
    )?;
    Ok((
        base_snapshot,
        MergeReport {
            tree_git_oid: store.project_tree_oid(&tree)?,
            tree,
            conflicts,
            subtrees_reused,
            exact_renames_applied,
        },
    ))
}

#[derive(Debug, Clone)]
enum RenameTrigger {
    ModifyDelete {
        path: Vec<u8>,
        surviving_on_main: bool,
    },
    PathCollision,
}

enum LabelSource<'a> {
    Explicit(&'a ConflictLabels),
    Lazy {
        base_snapshot: &'a Digest,
        main_snapshot: &'a Digest,
        branch_snapshot: &'a Digest,
        resolved: Option<ConflictLabels>,
    },
}

impl LabelSource<'_> {
    fn resolve(&mut self, store: &CasMerkleStore) -> Result<&ConflictLabels, D6StoreError> {
        match self {
            Self::Explicit(labels) => Ok(labels),
            Self::Lazy {
                base_snapshot,
                main_snapshot,
                branch_snapshot,
                resolved,
            } => {
                if resolved.is_none() {
                    let mut cache = HashMap::new();
                    let mut hex = |d: &Digest| -> Result<String, D6StoreError> {
                        Ok(store
                            .resolve_snapshot_oid_cached(None, d, &mut cache)?
                            .to_hex())
                    };
                    *resolved = Some(ConflictLabels {
                        base: hex(base_snapshot)?,
                        ours: hex(main_snapshot)?,
                        theirs: hex(branch_snapshot)?,
                    });
                }
                Ok(resolved.as_ref().expect("labels just resolved"))
            }
        }
    }
}

struct TreeMergeCtx<'a> {
    store: &'a CasMerkleStore,
    output: MergeOutput,
    attrs: &'a mut GitAttributes,
    labels: LabelSource<'a>,
    conflicts: Vec<MergeConflict>,
    subtrees_reused: usize,
    rename_triggers: Vec<RenameTrigger>,
}

enum MergeOutput {
    Store,
    Memory(HashMap<Digest, Tree>),
}

impl MergeOutput {
    fn on_damage(&self) -> OnDamage {
        match self {
            Self::Store => OnDamage::Remove,
            Self::Memory(_) => OnDamage::Keep,
        }
    }

    fn read_opt_tree(
        &self,
        store: &CasMerkleStore,
        digest: Option<&Digest>,
    ) -> Result<Tree, D6StoreError> {
        match digest {
            Some(d) => store.read_tree_cached_with(d, self.on_damage()),
            None => Ok(Tree::default()),
        }
    }

    fn read_blob(&self, store: &CasMerkleStore, digest: &Digest) -> Result<Vec<u8>, D6StoreError> {
        Ok(store.cas().read_blob_with(digest, self.on_damage())?)
    }

    fn read_blob_bounded(
        &self,
        store: &CasMerkleStore,
        digest: &Digest,
        max: usize,
    ) -> Result<Vec<u8>, D6StoreError> {
        let mut out = Vec::new();
        let mut sink = BoundedSink { out: &mut out, max };
        match store
            .cas()
            .stream_blob_with(digest, &mut sink, self.on_damage())
        {
            Ok(_) => Ok(out),
            Err(CasError::Io(err)) if err.kind() == io::ErrorKind::InvalidData => {
                Err(D6StoreError::InvalidInput(err.to_string()))
            }
            Err(err) => Err(err.into()),
        }
    }

    fn put_tree(&mut self, store: &CasMerkleStore, tree: Tree) -> Result<Digest, D6StoreError> {
        match self {
            Self::Store => store.put_tree_cached(&tree),
            Self::Memory(made) => {
                let digest = sha256_of(&tree.encode()?);
                made.insert(digest.clone(), tree);
                Ok(digest)
            }
        }
    }

    fn put_blob(
        &self,
        store: &CasMerkleStore,
        bytes: &[u8],
    ) -> Result<(Digest, u64), D6StoreError> {
        match self {
            Self::Store => store.put_bytes_blob(bytes),
            Self::Memory(_) => Ok((
                sha256_of(bytes),
                u64::try_from(bytes.len()).expect("slice length fits in u64"),
            )),
        }
    }

    fn empty_tree(&self, store: &CasMerkleStore) -> Result<Digest, D6StoreError> {
        match self {
            Self::Store => Ok(store.cas().put_empty_tree()?),
            Self::Memory(_) => Ok(empty_tree_digest()),
        }
    }

    fn flatten(
        &self,
        store: &CasMerkleStore,
        root: &Digest,
    ) -> Result<BTreeMap<Vec<u8>, TreeEntry>, D6StoreError> {
        let Self::Memory(made) = self else {
            return store.flatten_tree(root);
        };
        let mut leaves = BTreeMap::new();
        let mut pending = vec![(Vec::new(), root.clone())];
        while let Some((prefix, digest)) = pending.pop() {
            let tree = match made.get(&digest) {
                Some(t) => t.clone(),
                None => store.read_tree_cached_with(&digest, self.on_damage())?,
            };
            for entry in tree.entries {
                let path = join_rel(&prefix, &entry.name);
                if entry.kind == TreeEntryKind::Dir {
                    let sub = entry
                        .digest()
                        .ok_or_else(|| D6StoreError::InvalidInput("dir without digest".into()))?;
                    pending.push((path, sub));
                } else {
                    leaves.insert(path, entry);
                }
            }
        }
        Ok(leaves)
    }
}

fn walk_three_way(
    base: &[TreeEntry],
    main: &[TreeEntry],
    branch: &[TreeEntry],
    mut visit: impl FnMut(
        Vec<u8>,
        Option<&TreeEntry>,
        Option<&TreeEntry>,
        Option<&TreeEntry>,
    ) -> Result<(), D6StoreError>,
) -> Result<(), D6StoreError> {
    fn take<'a>(entries: &'a [TreeEntry], idx: &mut usize, name: &[u8]) -> Option<&'a TreeEntry> {
        let ent = entries.get(*idx).filter(|e| e.name == name)?;
        *idx += 1;
        Some(ent)
    }
    let (mut bi, mut mi, mut ri) = (0, 0, 0);
    while bi < base.len() || mi < main.len() || ri < branch.len() {
        let min_name = [base.get(bi), main.get(mi), branch.get(ri)]
            .into_iter()
            .flatten()
            .map(|e| e.name.as_slice())
            .min()
            .expect("at least one entry")
            .to_vec();
        let (be, me, re) = (
            take(base, &mut bi, &min_name),
            take(main, &mut mi, &min_name),
            take(branch, &mut ri, &min_name),
        );
        visit(min_name, be, me, re)?;
    }
    Ok(())
}

impl TreeMergeCtx<'_> {
    fn push_conflict(&mut self, rel_path: &[u8], kind: ConflictKind, detail: impl Into<String>) {
        self.conflicts.push(MergeConflict {
            path: TreePath::from_bytes(rel_path),
            kind,
            detail: detail.into(),
        });
    }

    fn push_dir_gitattributes(
        &mut self,
        rel_dir: &[u8],
        m_tree: &Tree,
    ) -> Result<bool, D6StoreError> {
        if let Ok(idx) = m_tree
            .entries
            .binary_search_by(|e| e.name.as_slice().cmp(b".gitattributes"))
            && let entry = &m_tree.entries[idx]
            && matches!(entry.kind, TreeEntryKind::File | TreeEntryKind::Executable)
            && let Some(digest) = entry.digest()
        {
            if entry.size > MAX_GITATTRIBUTES_BYTES as u64 {
                return Err(D6StoreError::InvalidInput(format!(
                    ".gitattributes exceeds {MAX_GITATTRIBUTES_BYTES} bytes"
                )));
            }
            let blob =
                self.output
                    .read_blob_bounded(self.store, &digest, MAX_GITATTRIBUTES_BYTES)?;
            self.attrs.push_dir_bytes(rel_dir, &blob)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn merge_dir_nodes(
        &mut self,
        rel_dir: &[u8],
        b_opt: Option<&Digest>,
        m_opt: Option<&Digest>,
        r_opt: Option<&Digest>,
        depth: usize,
    ) -> Result<Option<Digest>, D6StoreError> {
        if depth > MAX_TREE_DEPTH {
            return Err(D6StoreError::InvalidInput(format!(
                "tree depth exceeds maximum {MAX_TREE_DEPTH}"
            )));
        }
        if m_opt == r_opt || b_opt == r_opt {
            self.subtrees_reused += 1;
            return Ok(m_opt.cloned());
        }
        if b_opt == m_opt {
            self.subtrees_reused += 1;
            return Ok(r_opt.cloned());
        }
        let b_tree = self.output.read_opt_tree(self.store, b_opt)?;
        let m_tree = self.output.read_opt_tree(self.store, m_opt)?;
        let r_tree = self.output.read_opt_tree(self.store, r_opt)?;
        let pushed_attr = self.push_dir_gitattributes(rel_dir, &m_tree)?;
        let mut merged_entries = Vec::new();
        walk_three_way(
            &b_tree.entries,
            &m_tree.entries,
            &r_tree.entries,
            |min_name, b_ent, m_ent, r_ent| {
                let child_rel = join_rel(rel_dir, &min_name);
                let any_dir = [b_ent, m_ent, r_ent]
                    .into_iter()
                    .flatten()
                    .any(|e| e.kind == TreeEntryKind::Dir);
                let merged = if any_dir {
                    self.merge_dir_entry(&child_rel, min_name, b_ent, m_ent, r_ent, depth + 1)?
                } else {
                    self.merge_leaf(&child_rel, &min_name, b_ent, m_ent, r_ent)?
                };
                if let Some(ent) = merged {
                    merged_entries.push(ent);
                }
                Ok(())
            },
        )?;
        if pushed_attr {
            let _ = self.attrs.layers.pop();
        }
        if merged_entries.is_empty() {
            return Ok(None);
        }
        self.output
            .put_tree(self.store, Tree::from_entries(merged_entries)?)
            .map(Some)
    }

    fn merge_dir_entry(
        &mut self,
        child_rel: &[u8],
        min_name: Vec<u8>,
        b_ent: Option<&TreeEntry>,
        m_ent: Option<&TreeEntry>,
        r_ent: Option<&TreeEntry>,
        depth: usize,
    ) -> Result<Option<TreeEntry>, D6StoreError> {
        if depth > MAX_TREE_DEPTH {
            return Err(D6StoreError::InvalidInput(format!(
                "tree depth exceeds maximum {MAX_TREE_DEPTH}"
            )));
        }
        let is_dir = |e: Option<&TreeEntry>| e.is_some_and(|x| x.kind == TreeEntryKind::Dir);
        if [b_ent, m_ent, r_ent]
            .into_iter()
            .flatten()
            .all(|e| e.kind == TreeEntryKind::Dir)
        {
            return Ok(self
                .merge_dir_nodes(
                    child_rel,
                    b_ent.and_then(TreeEntry::digest).as_ref(),
                    m_ent.and_then(TreeEntry::digest).as_ref(),
                    r_ent.and_then(TreeEntry::digest).as_ref(),
                    depth,
                )?
                .map(|sub| TreeEntry::dir(min_name, &sub)));
        }
        if m_ent == b_ent && !is_dir(r_ent) {
            return Ok(r_ent.cloned());
        }
        if (r_ent == b_ent && !is_dir(m_ent)) || (m_ent == r_ent && !is_dir(b_ent)) {
            return Ok(m_ent.cloned());
        }
        self.rename_triggers.push(RenameTrigger::PathCollision);
        self.push_conflict(
            child_rel,
            ConflictKind::DirectoryFile,
            "directory vs file collision across branches",
        );
        Ok(m_ent.or(r_ent).cloned())
    }

    fn merge_leaf(
        &mut self,
        rel_path: &[u8],
        name: &[u8],
        b_ent: Option<&TreeEntry>,
        m_ent: Option<&TreeEntry>,
        r_ent: Option<&TreeEntry>,
    ) -> Result<Option<TreeEntry>, D6StoreError> {
        if m_ent == r_ent {
            if b_ent.is_some() && m_ent.is_none() {
                self.rename_triggers.push(RenameTrigger::PathCollision);
            }
            return Ok(m_ent.cloned());
        }
        if b_ent == m_ent {
            return Ok(r_ent.cloned());
        }
        if b_ent == r_ent {
            return Ok(m_ent.cloned());
        }
        match (b_ent, m_ent, r_ent) {
            (Some(_), Some(m), None) | (Some(_), None, Some(m)) => {
                let on_main = m_ent.is_some();
                self.rename_triggers.push(RenameTrigger::ModifyDelete {
                    path: rel_path.to_vec(),
                    surviving_on_main: on_main,
                });
                let msg = if on_main {
                    "modified on mainline and deleted on branch"
                } else {
                    "deleted on mainline and modified on branch"
                };
                self.push_conflict(rel_path, ConflictKind::ModifyDelete, msg);
                Ok(Some(m.clone()))
            }
            (None, Some(m), Some(r)) => {
                self.rename_triggers.push(RenameTrigger::PathCollision);
                self.merge_two_leaves(rel_path, name, None, m, r).map(Some)
            }
            (Some(b), Some(m), Some(r)) => self
                .merge_two_leaves(rel_path, name, Some(b), m, r)
                .map(Some),
            _ => unreachable!("handled by equality short-circuits"),
        }
    }

    fn resolve_regular_kind(
        &mut self,
        rel_path: &[u8],
        b_opt: Option<&TreeEntry>,
        m: &TreeEntry,
        r: &TreeEntry,
    ) -> Option<TreeEntryKind> {
        let (resolved_kind, mode_conflict) =
            merge_leaf_kinds(b_opt.map(|e| e.kind), m.kind, r.kind);
        let Some(merged_kind) = resolved_kind else {
            let kind = match (m.kind, r.kind) {
                (TreeEntryKind::Gitlink, _) | (_, TreeEntryKind::Gitlink) => ConflictKind::Gitlink,
                (TreeEntryKind::Symlink, _) | (_, TreeEntryKind::Symlink) => ConflictKind::Symlink,
                _ => ConflictKind::ModeConflict,
            };
            self.push_conflict(
                rel_path,
                kind,
                format!("incompatible entry kinds: {:?} vs {:?}", m.kind, r.kind),
            );
            return None;
        };
        let reject = match merged_kind {
            TreeEntryKind::Symlink => Some((
                ConflictKind::Symlink,
                "conflicting symlink target modifications",
            )),
            TreeEntryKind::Gitlink => Some((
                ConflictKind::Gitlink,
                "conflicting submodule gitlink commits",
            )),
            TreeEntryKind::Dir => unreachable!("Dir handled before merge_two_leaves"),
            TreeEntryKind::File | TreeEntryKind::Executable if mode_conflict => Some((
                ConflictKind::ModeConflict,
                "mode conflict on newly added regular file (0644 vs 0755)",
            )),
            TreeEntryKind::File | TreeEntryKind::Executable => None,
        };
        if let Some((kind, msg)) = reject {
            self.push_conflict(rel_path, kind, msg);
            return None;
        }
        Some(merged_kind)
    }

    fn merge_two_leaves(
        &mut self,
        rel_path: &[u8],
        name: &[u8],
        b_opt: Option<&TreeEntry>,
        m: &TreeEntry,
        r: &TreeEntry,
    ) -> Result<TreeEntry, D6StoreError> {
        let Some(merged_kind) = self.resolve_regular_kind(rel_path, b_opt, m, r) else {
            return Ok(m.clone());
        };
        let make = |digest: &Digest, size: u64| match merged_kind {
            TreeEntryKind::Executable => TreeEntry::executable(name, digest, size),
            _ => TreeEntry::file(name, digest, size),
        };
        if m.id == r.id && m.size == r.size {
            return Ok(make(&m.digest().expect("file digest"), m.size));
        }
        if b_opt.is_some_and(|b| b.size > GIT_POINTER_THRESHOLD)
            || m.size > GIT_POINTER_THRESHOLD
            || r.size > GIT_POINTER_THRESHOLD
        {
            self.push_conflict(
                rel_path,
                ConflictKind::Binary,
                "blob exceeds GIT_POINTER_THRESHOLD (100 MiB) binary cap",
            );
            return Ok(m.clone());
        }
        let path_attrs = self.attrs.resolve_path(rel_path);
        match &path_attrs.merge {
            MergeDriver::Binary => {
                self.push_conflict(
                    rel_path,
                    ConflictKind::Binary,
                    "binary attribute or -merge forbids 3-way line merge",
                );
                return Ok(m.clone());
            }
            MergeDriver::Custom(driver_name) => {
                self.push_conflict(
                    rel_path,
                    ConflictKind::UnsupportedMergeDriver(driver_name.clone()),
                    format!("unsupported custom merge driver merge={driver_name}"),
                );
                return Ok(m.clone());
            }
            MergeDriver::Text | MergeDriver::Union => {}
        }
        let b_bytes = match b_opt.and_then(TreeEntry::digest) {
            Some(d) => self.output.read_blob(self.store, &d)?,
            None => Vec::new(),
        };
        let m_bytes = self
            .output
            .read_blob(self.store, &m.digest().expect("file digest"))?;
        let r_bytes = self
            .output
            .read_blob(self.store, &r.digest().expect("file digest"))?;
        if is_binary_buffer(&b_bytes) || is_binary_buffer(&m_bytes) || is_binary_buffer(&r_bytes) {
            self.push_conflict(
                rel_path,
                ConflictKind::Binary,
                "NUL byte detected in file contents (binary merge conflict)",
            );
            return Ok(m.clone());
        }
        let labels = self.labels.resolve(self.store)?;
        let merged = merge_text_3way(
            &b_bytes,
            &m_bytes,
            &r_bytes,
            &path_attrs.merge,
            path_attrs.conflict_marker_size,
            labels,
        );
        let (blob_digest, blob_size) = self.output.put_blob(self.store, &merged.bytes)?;
        if merged.conflicted {
            let (kind, detail) = if b_opt.is_none() {
                (
                    ConflictKind::AddAdd,
                    "add/add content conflict with diff3 markers",
                )
            } else {
                (
                    ConflictKind::Content,
                    "3-way line content conflict with diff3 markers",
                )
            };
            self.push_conflict(rel_path, kind, detail);
        }
        Ok(make(&blob_digest, blob_size))
    }
}

fn merge_leaf_kinds(
    b_kind: Option<TreeEntryKind>,
    m_kind: TreeEntryKind,
    r_kind: TreeEntryKind,
) -> (Option<TreeEntryKind>, bool) {
    if m_kind == r_kind {
        return (Some(m_kind), false);
    }
    let is_reg = |k: TreeEntryKind| matches!(k, TreeEntryKind::File | TreeEntryKind::Executable);
    if !is_reg(m_kind) || !is_reg(r_kind) {
        return (None, false);
    }
    match b_kind {
        Some(bk) if bk == m_kind => (Some(r_kind), false),
        Some(_) => (Some(m_kind), false),
        None => (Some(m_kind), true),
    }
}

#[derive(Default)]
struct SideDiff {
    deleted: BTreeMap<Vec<u8>, TreeEntry>,
    added: BTreeMap<Vec<u8>, TreeEntry>,
}

type FlatTree = BTreeMap<Vec<u8>, TreeEntry>;
type RenameMap = BTreeMap<Vec<u8>, Vec<u8>>;

fn resolve_renames(
    store: &CasMerkleStore,
    output: &mut MergeOutput,
    [base_tree, main_tree, branch_tree, pass1_tree]: [&Digest; 4],
    triggers: &[RenameTrigger],
    conflicts: &mut Vec<MergeConflict>,
) -> Result<(Digest, usize, usize), D6StoreError> {
    fn rev(m: &RenameMap) -> HashMap<&[u8], &[u8]> {
        m.iter()
            .map(|(s, d)| (d.as_slice(), s.as_slice()))
            .collect()
    }
    let (mut main_diff, mut branch_diff, mut extra_reused) =
        (SideDiff::default(), SideDiff::default(), 0_usize);
    walk_side_diffs(
        store,
        output,
        b"",
        ([Some(base_tree), Some(main_tree), Some(branch_tree)], 0),
        &mut main_diff,
        &mut branch_diff,
        &mut extra_reused,
    )?;
    let (main_renames, branch_renames) = (
        detect_unique_exact_renames(&main_diff),
        detect_unique_exact_renames(&branch_diff),
    );
    if main_renames.is_empty() && branch_renames.is_empty() {
        return Ok((pass1_tree.clone(), 0, 0));
    }
    let (mut flat_result, main_flat, branch_flat) = (
        output.flatten(store, pass1_tree)?,
        output.flatten(store, main_tree)?,
        output.flatten(store, branch_tree)?,
    );
    let (main_rev, branch_rev) = (rev(&main_renames), rev(&branch_renames));
    let (mut clear_paths, mut applied, mut tree_dirty) = (BTreeSet::new(), 0_usize, false);
    for trigger in triggers {
        let RenameTrigger::ModifyDelete {
            path: src,
            surviving_on_main,
        } = trigger
        else {
            continue;
        };
        let (ren_map, other_rev, surv_flat, ren_flat) = if *surviving_on_main {
            (&branch_renames, &main_rev, &main_flat, &branch_flat)
        } else {
            (&main_renames, &branch_rev, &branch_flat, &main_flat)
        };
        let Some(dst) = ren_map.get(src) else {
            continue;
        };
        let (Some(mod_ent), Some(ren_ent)) = (surv_flat.get(src), ren_flat.get(dst)) else {
            continue;
        };
        if let Some(c) =
            check_rename_collision(src, dst, ren_ent, surv_flat, other_rev, &flat_result)
        {
            conflicts.push(c);
            continue;
        }
        let merged =
            merge_rename_destination_entry(dst, ren_ent, mod_ent, *surviving_on_main, conflicts);
        flat_result.remove(src);
        flat_result.insert(dst.clone(), merged);
        clear_paths.insert(src.clone());
        applied += 1;
        tree_dirty = true;
    }
    record_rename_rename_conflicts(
        &main_renames,
        &branch_renames,
        &main_rev,
        &branch_rev,
        &mut flat_result,
        (&mut clear_paths, &mut applied, &mut tree_dirty),
        conflicts,
    );
    if !clear_paths.is_empty() {
        conflicts.retain(|c| {
            !(c.kind == ConflictKind::ModifyDelete && clear_paths.contains(c.path.as_bytes()))
        });
    }
    if !tree_dirty {
        return Ok((pass1_tree.clone(), applied, 0));
    }
    let tree = if flat_result.is_empty() {
        output.empty_tree(store)?
    } else {
        let items = flat_result.iter().map(|(k, v)| (k.as_slice(), v)).collect();
        build_subtree_recursive(store, output, items, 0)?
    };
    Ok((tree, applied, extra_reused))
}

fn check_rename_collision(
    src: &[u8],
    dst: &[u8],
    ren_ent: &TreeEntry,
    surv_flat: &FlatTree,
    other_rev: &HashMap<&[u8], &[u8]>,
    flat_result: &FlatTree,
) -> Option<MergeConflict> {
    if surv_flat
        .get(dst)
        .is_some_and(|a| !other_rev.contains_key(dst) && a != ren_ent)
    {
        return Some(MergeConflict {
            path: TreePath::from_bytes(dst),
            kind: ConflictKind::RenameAdd,
            detail: format!(
                "exact rename {} -> {} collides with independent file at destination",
                String::from_utf8_lossy(src),
                String::from_utf8_lossy(dst),
            ),
        });
    }
    has_dir_conflict_at(flat_result, dst).then(|| MergeConflict {
        path: TreePath::from_bytes(dst),
        kind: ConflictKind::DirectoryFile,
        detail: "exact rename target collides with existing directory/file".into(),
    })
}

fn record_rename_rename_conflicts(
    main_renames: &RenameMap,
    branch_renames: &RenameMap,
    main_rev: &HashMap<&[u8], &[u8]>,
    branch_rev: &HashMap<&[u8], &[u8]>,
    flat_result: &mut FlatTree,
    (clear_paths, applied, tree_dirty): (&mut BTreeSet<Vec<u8>>, &mut usize, &mut bool),
    conflicts: &mut Vec<MergeConflict>,
) {
    for (src, dst_main) in main_renames {
        if let Some(dst_branch) = branch_renames.get(src) {
            if dst_main == dst_branch {
                *tree_dirty |= flat_result.remove(src).is_some();
                clear_paths.insert(src.clone());
                *applied += 1;
            } else {
                conflicts.push(MergeConflict {
                    path: TreePath::from_bytes(src.clone()),
                    kind: ConflictKind::RenameRename,
                    detail: format!(
                        "rename/rename (1to2): {} -> {} vs {}",
                        String::from_utf8_lossy(src),
                        String::from_utf8_lossy(dst_main),
                        String::from_utf8_lossy(dst_branch)
                    ),
                });
            }
        }
    }
    for (dst, src_main) in main_rev {
        if let Some(src_branch) = branch_rev.get(dst)
            && src_main != src_branch
        {
            conflicts.push(MergeConflict {
                path: TreePath::from_bytes(*dst),
                kind: ConflictKind::RenameRename,
                detail: format!(
                    "rename/rename (2to1) onto {}: {} vs {}",
                    String::from_utf8_lossy(dst),
                    String::from_utf8_lossy(src_main),
                    String::from_utf8_lossy(src_branch)
                ),
            });
        }
    }
    for c in conflicts.iter_mut() {
        if c.kind == ConflictKind::AddAdd {
            let p = c.path.as_bytes();
            if main_rev.contains_key(p) ^ branch_rev.contains_key(p) {
                c.kind = ConflictKind::RenameAdd;
            }
        }
    }
}

fn merge_rename_destination_entry(
    dst: &[u8],
    base_and_renamer: &TreeEntry,
    modifier: &TreeEntry,
    modifier_is_main: bool,
    conflicts: &mut Vec<MergeConflict>,
) -> TreeEntry {
    let dst_name = dst.rsplit(|&b| b == b'/').next().unwrap_or(dst);
    let (m_kind, r_kind) = if modifier_is_main {
        (modifier.kind, base_and_renamer.kind)
    } else {
        (base_and_renamer.kind, modifier.kind)
    };
    let kind = if let Some(k) = merge_leaf_kinds(Some(base_and_renamer.kind), m_kind, r_kind).0 {
        k
    } else {
        conflicts.push(MergeConflict {
            path: TreePath::from_bytes(dst),
            kind: ConflictKind::ModeConflict,
            detail: "incompatible entry kind during exact rename merge".into(),
        });
        modifier.kind
    };
    TreeEntry {
        kind,
        name: dst_name.to_vec(),
        id: modifier.id,
        size: modifier.size,
    }
}

fn has_dir_conflict_at(flat: &FlatTree, path: &[u8]) -> bool {
    if flat.contains_key(path) {
        return false;
    }
    if has_descendant(flat, path) {
        return true;
    }
    let mut off = 0;
    while let Some(pos) = path[off..].iter().position(|&b| b == b'/') {
        if flat.contains_key(&path[..off + pos]) {
            return true;
        }
        off += pos + 1;
    }
    false
}

fn walk_side_diffs(
    store: &CasMerkleStore,
    output: &MergeOutput,
    rel_dir: &[u8],
    ([b_opt, m_opt, r_opt], depth): ([Option<&Digest>; 3], usize),
    main_diff: &mut SideDiff,
    branch_diff: &mut SideDiff,
    reused: &mut usize,
) -> Result<(), D6StoreError> {
    if depth > MAX_TREE_DEPTH {
        return Err(D6StoreError::InvalidInput(format!(
            "tree depth exceeds maximum {MAX_TREE_DEPTH}"
        )));
    }
    if b_opt == m_opt && b_opt == r_opt {
        *reused += 1;
        return Ok(());
    }
    let b_tree = output.read_opt_tree(store, b_opt)?;
    let m_tree = output.read_opt_tree(store, m_opt)?;
    let r_tree = output.read_opt_tree(store, r_opt)?;
    walk_three_way(
        &b_tree.entries,
        &m_tree.entries,
        &r_tree.entries,
        |min_name, b_ent, m_ent, r_ent| {
            if b_ent == m_ent && b_ent == r_ent {
                *reused += 1;
                return Ok(());
            }
            let child_rel = join_rel(rel_dir, &min_name);
            for (s_ent, diff) in [(m_ent, &mut *main_diff), (r_ent, &mut *branch_diff)] {
                match (
                    b_ent.filter(|e| e.kind != TreeEntryKind::Dir),
                    s_ent.filter(|e| e.kind != TreeEntryKind::Dir),
                ) {
                    (Some(b), None) => {
                        diff.deleted.insert(child_rel.clone(), b.clone());
                    }
                    (None, Some(s)) => {
                        diff.added.insert(child_rel.clone(), s.clone());
                    }
                    _ => {}
                }
            }
            let sub = |e: Option<&TreeEntry>| {
                e.filter(|x| x.kind == TreeEntryKind::Dir)
                    .and_then(TreeEntry::digest)
            };
            let (bs, ms, rs) = (sub(b_ent), sub(m_ent), sub(r_ent));
            if bs.is_some() || ms.is_some() || rs.is_some() {
                walk_side_diffs(
                    store,
                    output,
                    &child_rel,
                    ([bs.as_ref(), ms.as_ref(), rs.as_ref()], depth + 1),
                    main_diff,
                    branch_diff,
                    reused,
                )?;
            }
            Ok(())
        },
    )
}

type ContentKey = (TreeEntryKind, [u8; 32], u64);

fn detect_unique_exact_renames(diff: &SideDiff) -> RenameMap {
    fn group(m: &FlatTree) -> HashMap<ContentKey, Vec<&[u8]>> {
        let mut by_id: HashMap<_, Vec<&[u8]>> = HashMap::new();
        for (p, e) in m {
            let kind = match e.kind {
                TreeEntryKind::File | TreeEntryKind::Executable => TreeEntryKind::File,
                other => other,
            };
            by_id
                .entry((kind, e.id, e.size))
                .or_default()
                .push(p.as_slice());
        }
        by_id
    }
    let (del_by_id, add_by_id) = (group(&diff.deleted), group(&diff.added));
    del_by_id
        .into_iter()
        .filter_map(|(id, srcs)| {
            let [src] = srcs.as_slice() else { return None };
            let [dst] = add_by_id.get(&id)?.as_slice() else {
                return None;
            };
            Some((src.to_vec(), dst.to_vec()))
        })
        .collect()
}

fn build_subtree_recursive(
    store: &CasMerkleStore,
    output: &mut MergeOutput,
    items: Vec<(&[u8], &TreeEntry)>,
    depth: usize,
) -> Result<Digest, D6StoreError> {
    if depth > MAX_TREE_DEPTH {
        return Err(D6StoreError::InvalidInput(format!(
            "tree depth exceeds maximum {MAX_TREE_DEPTH}"
        )));
    }
    let mut groups: BTreeMap<&[u8], Vec<(&[u8], &TreeEntry)>> = BTreeMap::new();
    let mut leaves = Vec::new();
    for (rel, ent) in items {
        if let Some(slash) = rel.iter().position(|&b| b == b'/') {
            groups
                .entry(&rel[..slash])
                .or_default()
                .push((&rel[slash + 1..], ent));
        } else {
            leaves.push(TreeEntry {
                kind: ent.kind,
                name: rel.to_vec(),
                id: ent.id,
                size: ent.size,
            });
        }
    }
    for (dir_name, sub_items) in groups {
        let sub_digest = build_subtree_recursive(store, output, sub_items, depth + 1)?;
        leaves.push(TreeEntry::dir(dir_name, &sub_digest));
    }
    output.put_tree(store, Tree::from_entries(leaves)?)
}

/// Inputs for [`build_merge_commit_v2`].
#[derive(Debug, Clone)]
pub struct MergeCommitV2Spec<'a> {
    /// First parent (current target/main head commit digest).
    pub main_snapshot: &'a Digest,
    /// Second parent (source/branch head commit digest).
    pub branch_snapshot: &'a Digest,
    /// Pre-computed merged `spawn-tree-v1` root digest.
    pub merged_tree: &'a Digest,
    /// Optional precomputed 40-hex OID of `main_snapshot`.
    pub main_git_oid: Option<GitOid>,
    /// Optional precomputed 40-hex OID of `branch_snapshot`.
    pub branch_git_oid: Option<GitOid>,
    /// Commit timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
    /// Closed producing actor provenance.
    pub actor: &'a CommitActor,
    /// Closed commit origin.
    pub origin: CommitOrigin,
    /// Optional mission/task ID attached structurally to `intent.task_id`.
    pub task_id: Option<i64>,
    /// Optional transcript digest/URI reference.
    pub transcript_ref: Option<&'a str>,
    /// Commit message summary/body.
    pub message: &'a str,
}

/// Constructed first-parent merge `spawn-commit-v2` persisted in `spawn-cas`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltMergeCommitV2 {
    /// Canonical `spawn-commit-v2` SHA-256 digest.
    pub snapshot_id: Digest,
    /// Stored `CommitV2` object.
    pub commit: CommitV2,
    /// Projected deterministic 40-hex commit OID.
    pub git_oid: GitOid,
    /// Projected deterministic 40-hex root tree OID.
    pub tree_git_oid: GitOid,
}

/// Construct and store a first-parent native `spawn-commit-v2` merge commit and project its Git OIDs.
pub fn build_merge_commit_v2(
    store: &CasMerkleStore,
    spec: &MergeCommitV2Spec<'_>,
) -> Result<BuiltMergeCommitV2, D6StoreError> {
    let mut cache = HashMap::new();
    let mut oid = |opt: Option<GitOid>, snap: &Digest| -> Result<GitOid, D6StoreError> {
        match opt {
            Some(o) => Ok(o),
            None => store.resolve_snapshot_oid_cached(None, snap, &mut cache),
        }
    };
    let main_oid = oid(spec.main_git_oid, spec.main_snapshot)?;
    let branch_oid = oid(spec.branch_git_oid, spec.branch_snapshot)?;
    if has_tombstoned_large_trailer(spec.message.as_bytes()) {
        return Err(D6StoreError::InvalidInput(format!(
            "tombstoned {LARGE_FILE_TRAILER} trailer is forbidden in D6 merge commits"
        )));
    }
    let trimmed = spec.message.trim_end_matches('\n');
    let message = if trimmed.is_empty() {
        format!("spawn: merge {}", spec.branch_snapshot)
    } else {
        trimmed.to_string()
    };
    let commit = CommitV2 {
        tree: spec.merged_tree.clone(),
        parents: vec![spec.main_snapshot.clone(), spec.branch_snapshot.clone()],
        at_ms: spec.created_at_ms,
        actor: spec.actor.clone(),
        intent: CommitIntent {
            origin: spec.origin,
            task_id: spec.task_id,
            transcript_ref: spec.transcript_ref.map(str::to_string),
            message,
        },
        git_compat_body: None,
    };
    let snapshot_id = store.cas().put_commit_v2(&commit)?;
    let tree_git_oid = store.project_tree_oid(spec.merged_tree)?;
    let git_oid = store
        .project_commit_object_oid(&CommitObject::V2(commit.clone()), &[main_oid, branch_oid])?;
    Ok(BuiltMergeCommitV2 {
        snapshot_id,
        commit,
        git_oid,
        tree_git_oid,
    })
}
