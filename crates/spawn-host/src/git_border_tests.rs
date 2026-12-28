#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::*;

#[test]
fn read_git_commit_rejects_body_over_max_object_bytes() {
    let base = std::env::temp_dir().join(format!(
        "spawn-git-commit-size-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let repo = base.join("repo.git");
    fs::create_dir_all(&repo).unwrap();
    let ok = crate::git_process::test_git_command()
        .current_dir(&repo)
        .args(["init", "--bare", "."])
        .status()
        .unwrap();
    assert!(ok.success());
    let message = vec![b'x'; usize::try_from(MAX_GIT_OBJECT_BYTES).unwrap() + 1];
    let mut script = Vec::new();
    script.extend_from_slice(b"commit refs/heads/main\n");
    script.extend_from_slice(b"committer Test <t@local> 1700000000 +0000\n");
    script.extend_from_slice(format!("data {}\n", message.len()).as_bytes());
    script.extend_from_slice(&message);
    script.push(b'\n');
    script.extend_from_slice(b"M 100644 inline f\ndata 2\nok\n");
    let mut child = crate::git_process::test_git_command()
        .current_dir(&repo)
        .arg("fast-import")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&script).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "fast-import: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let adapter = GitBorderAdapter::new();
    let oid_out = adapter
        .git_bare(&repo)
        .args(["rev-parse", "refs/heads/main"])
        .output()
        .unwrap();
    assert!(oid_out.status.success());
    let oid = GitOid::parse_hex(String::from_utf8(oid_out.stdout).unwrap().trim()).unwrap();
    let Err(err) = adapter.read_git_commit(&repo, oid) else {
        panic!("oversized commit body must be rejected");
    };
    assert!(
        matches!(err, D6StoreError::InvalidInput(ref msg) if msg.contains("exceeds")),
        "{err}"
    );
    let _ = fs::remove_dir_all(&base);
}
