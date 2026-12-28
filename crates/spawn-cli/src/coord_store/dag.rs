//! Direct Cargo workspace crate dependency BFS shared by `integrate` and `preflight`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use serde::Serialize;
use spawn_core::coord::RepoPath;
use spawn_host::agent_files::read_regular;
use spawn_host::tree_path::TreePath;

pub(crate) const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct WorkspaceImpact {
    pub(crate) root_wide: bool,
    pub(crate) direct_crates: BTreeSet<String>,
    pub(crate) downstream_crates: BTreeSet<String>,
    pub(crate) impacted_crates: Vec<String>,
    pub(crate) unaffected_crates: Vec<String>,
    pub(crate) recommended_fast_commands: Vec<String>,
}

struct ParsedMember {
    package_name: String,
    member_rel: String,
    build_deps: BTreeSet<String>,
    dev_deps: BTreeSet<String>,
}

fn read_manifest_from_fs(repo_root: &Path, rel: &str) -> Result<Option<String>, String> {
    let limit = u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX);
    let Some((bytes, _, more)) = read_regular(repo_root, &TreePath::from(rel), limit)
        .map_err(|e| format!("read {rel}: {e}"))?
    else {
        return Ok(None);
    };
    if more {
        return Err(format!(
            "{rel} exceeds {MAX_MANIFEST_BYTES} byte manifest cap"
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("{rel} is not valid UTF-8"))
}

fn parse_manifest_toml(rel: &str, text: &str) -> Result<serde_json::Value, String> {
    if text.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "{rel} exceeds {MAX_MANIFEST_BYTES} byte manifest cap"
        ));
    }
    crate::toml_parser::parse(text).map_err(|e| format!("parse {rel}: {e}"))
}

fn is_root_wide_path(path: &RepoPath) -> bool {
    let raw = path.as_str();
    matches!(
        raw,
        "Cargo.toml" | "Cargo.lock" | "rustfmt.toml" | "clippy.toml" | ".clippy.toml" | ".cargo"
    ) || raw.starts_with(".cargo/")
}

fn dir_covers(dir: &str, path: &RepoPath) -> bool {
    let raw = path.as_str();
    raw == dir
        || raw
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn collect_table_deps(
    obj: &serde_json::Map<String, serde_json::Value>,
    build_deps: &mut BTreeSet<String>,
    dev_deps: &mut BTreeSet<String>,
) {
    for (section, is_dev) in [
        ("dependencies", false),
        ("build-dependencies", false),
        ("dev-dependencies", true),
    ] {
        let Some(map) = obj.get(section).and_then(serde_json::Value::as_object) else {
            continue;
        };
        let out = if is_dev {
            &mut *dev_deps
        } else {
            &mut *build_deps
        };
        for (alias, spec) in map {
            let pkg = spec
                .get("package")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(alias.as_str());
            out.insert(pkg.to_owned());
        }
    }
}

fn parse_manifest_deps(manifest: &serde_json::Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut build_deps, mut dev_deps) = (BTreeSet::new(), BTreeSet::new());
    if let Some(obj) = manifest.as_object() {
        collect_table_deps(obj, &mut build_deps, &mut dev_deps);
        if let Some(targets) = obj.get("target").and_then(serde_json::Value::as_object) {
            for t in targets.values().filter_map(serde_json::Value::as_object) {
                collect_table_deps(t, &mut build_deps, &mut dev_deps);
            }
        }
    }
    (build_deps, dev_deps)
}

fn read_parsed_members<F>(
    read_manifest: &mut F,
) -> Result<(Vec<ParsedMember>, BTreeSet<String>), String>
where
    F: FnMut(&str) -> Result<Option<String>, String>,
{
    let root_text =
        read_manifest("Cargo.toml")?.ok_or_else(|| "Cargo.toml is missing".to_owned())?;
    let root = parse_manifest_toml("Cargo.toml", &root_text)?;
    let members = root
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "Cargo.toml has no [workspace].members array".to_owned())?;
    let (mut parsed, mut pkg_names) = (Vec::with_capacity(members.len()), BTreeSet::new());
    for entry in members {
        let Some(rel) = entry.as_str() else { continue };
        let member_rel = rel.trim().trim_end_matches('/').to_owned();
        if RepoPath::new(&member_rel).is_err() {
            continue;
        }
        let manifest_rel = format!("{member_rel}/Cargo.toml");
        let text = read_manifest(&manifest_rel)?
            .ok_or_else(|| format!("workspace member manifest {manifest_rel} is missing"))?;
        let manifest = parse_manifest_toml(&manifest_rel, &text)?;
        let Some(package_name) = manifest
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let (build_deps, dev_deps) = parse_manifest_deps(&manifest);
        pkg_names.insert(package_name.clone());
        parsed.push(ParsedMember {
            package_name,
            member_rel,
            build_deps,
            dev_deps,
        });
    }
    if parsed.is_empty() {
        return Err("workspace Cargo.toml yielded no valid member crates".to_owned());
    }
    Ok((parsed, pkg_names))
}

pub(crate) fn compute_workspace_impact_with_reader<F>(
    mut read_manifest: F,
    touched: &[RepoPath],
) -> Result<WorkspaceImpact, String>
where
    F: FnMut(&str) -> Result<Option<String>, String>,
{
    let (parsed, all_crates) = read_parsed_members(&mut read_manifest)?;
    if touched.iter().any(is_root_wide_path) {
        return Ok(WorkspaceImpact {
            root_wide: true,
            impacted_crates: all_crates.iter().cloned().collect(),
            direct_crates: all_crates,
            downstream_crates: BTreeSet::new(),
            unaffected_crates: Vec::new(),
            recommended_fast_commands: vec!["cargo test --workspace --locked".to_owned()],
        });
    }
    let mut build_dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut dev_dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut direct_crates = BTreeSet::new();
    for m in parsed {
        if touched.iter().any(|p| dir_covers(&m.member_rel, p)) {
            direct_crates.insert(m.package_name.clone());
        }
        for dep in m.build_deps {
            if dep != m.package_name && all_crates.contains(&dep) {
                build_dependents
                    .entry(dep)
                    .or_default()
                    .insert(m.package_name.clone());
            }
        }
        for dep in m.dev_deps {
            if dep != m.package_name && all_crates.contains(&dep) {
                dev_dependents
                    .entry(dep)
                    .or_default()
                    .insert(m.package_name.clone());
            }
        }
    }
    let mut downstream_crates = BTreeSet::new();
    let mut queue: VecDeque<String> = direct_crates.iter().cloned().collect();
    while let Some(pkg) = queue.pop_front() {
        if let Some(users) = build_dependents.get(&pkg) {
            for user in users {
                if !direct_crates.contains(user) && downstream_crates.insert(user.clone()) {
                    queue.push_back(user.clone());
                }
            }
        }
    }
    let affected: Vec<String> = direct_crates.union(&downstream_crates).cloned().collect();
    for pkg in &affected {
        if let Some(users) = dev_dependents.get(pkg) {
            downstream_crates.extend(
                users
                    .iter()
                    .filter(|u| !direct_crates.contains(*u))
                    .cloned(),
            );
        }
    }
    let impacted_set: BTreeSet<String> = direct_crates.union(&downstream_crates).cloned().collect();
    let impacted_crates: Vec<String> = impacted_set.iter().cloned().collect();
    let unaffected_crates: Vec<String> = all_crates.difference(&impacted_set).cloned().collect();
    let recommended_fast_commands = impacted_crates
        .iter()
        .map(|c| format!("cargo test -p {c} --locked"))
        .collect();
    Ok(WorkspaceImpact {
        root_wide: false,
        direct_crates,
        downstream_crates,
        impacted_crates,
        unaffected_crates,
        recommended_fast_commands,
    })
}

pub(crate) fn compute_workspace_impact(
    repo_root: &Path,
    touched: &[RepoPath],
) -> Result<WorkspaceImpact, String> {
    compute_workspace_impact_with_reader(|rel| read_manifest_from_fs(repo_root, rel), touched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_impact_isolation_downstream_renamed_dev_deps_and_symlinks() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap();
        let cli = compute_workspace_impact(
            repo_root,
            &[RepoPath::new("crates/spawn-cli/src/main.rs").unwrap()],
        )
        .unwrap();
        assert!(!cli.root_wide && cli.impacted_crates == ["spawn-cli"]);
        assert!(cli.unaffected_crates.iter().any(|c| c == "spawn-core"));
        assert!(cli.unaffected_crates.iter().any(|c| c == "spawn-postgres"));

        let core = compute_workspace_impact(
            repo_root,
            &[RepoPath::new("crates/spawn-core/src/coord/chain.rs").unwrap()],
        )
        .unwrap();
        assert!(core.direct_crates.contains("spawn-core"));
        assert!(
            core.downstream_crates.contains("spawn-cli")
                && core.downstream_crates.contains("spawn-postgres")
        );
        assert!(core.unaffected_crates.iter().any(|c| c == "spawn-cas"));
        assert!(core.unaffected_crates.iter().any(|c| c == "spawn-kdf"));

        let manifests = BTreeMap::from([
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/a\", \"crates/b\", \"crates/c\", \"crates/d\"]\n",
            ),
            (
                "crates/a/Cargo.toml",
                "[package]\nname = \"pkg-a\"\nversion = \"0.1.0\"\n[dev-dependencies]\npkg-b = { path = \"../b\" }\n",
            ),
            (
                "crates/b/Cargo.toml",
                "[package]\nname = \"pkg-b\"\nversion = \"0.1.0\"\n[target.'cfg(unix)'.dependencies]\nrenamed = { package = \"pkg-a\", version = \"0.1\" }\n",
            ),
            (
                "crates/c/Cargo.toml",
                "[package]\nname = \"pkg-c\"\nversion = \"0.1.0\"\n[dev-dependencies]\npkg-b = { path = \"../b\" }\n",
            ),
            (
                "crates/d/Cargo.toml",
                "[package]\nname = \"pkg-d\"\nversion = \"0.1.0\"\n",
            ),
        ]);
        let impact = compute_workspace_impact_with_reader(
            |rel| Ok(manifests.get(rel).map(|s| (*s).to_owned())),
            &[RepoPath::new("crates/a/src/lib.rs").unwrap()],
        )
        .unwrap();
        assert!(
            impact.direct_crates.contains("pkg-a")
                && impact.downstream_crates.contains("pkg-b")
                && impact.downstream_crates.contains("pkg-c")
        );
        assert!(impact.unaffected_crates.iter().any(|c| c == "pkg-d"));

        #[cfg(unix)]
        {
            let tmp = std::env::temp_dir().join(format!("spawn-dag-sym-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(tmp.join("real_member")).unwrap();
            std::fs::write(
                tmp.join("real_member/Cargo.toml"),
                "[package]\nname=\"x\"\n",
            )
            .unwrap();
            std::fs::write(
                tmp.join("Cargo.toml"),
                "[workspace]\nmembers = [\"sym_member\"]\n",
            )
            .unwrap();
            std::os::unix::fs::symlink(tmp.join("real_member"), tmp.join("sym_member")).unwrap();
            let err =
                compute_workspace_impact(&tmp, &[RepoPath::new("sym_member/src/lib.rs").unwrap()])
                    .unwrap_err();
            assert!(
                err.contains("sym_member") || err.contains("symlink"),
                "{err}"
            );
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }
}
