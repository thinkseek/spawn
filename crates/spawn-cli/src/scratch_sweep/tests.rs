//! Scratch-sweep contract matrices: claim/FS rules, TOCTOU stage hooks,
//! fake & real `/proc` in-use proofs, SHA-256 digest binding, CLI flags,
//! worker target cleanup, and real PostgreSQL `session_runs` checks.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::{
    Args, EXCUSED, Inputs, Proof, Stage, TERMINAL, Worker, WorkerTask, args, in_use, mapped,
    session_runs, snapshot, sweep, under, worker_folders, worker_of,
};
use crate::scratch_owner::{Claim, OWNER_FILE};
use sha2::Digest as _;

const HOUR_MS: i64 = 3_600_000;
const SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# a test's\n";
const BTIME: i64 = 1_000;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let root = crate::storage::tests::scratch(tag);
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            assert!(!root.starts_with(&home), "scratch inside HOME");
        }
        let root = std::fs::canonicalize(&root).expect("resolve");
        std::fs::create_dir_all(root.join("proc")).expect("proc");
        std::fs::write(root.join("proc/stat"), format!("cpu 0\nbtime {BTIME}\n")).expect("stat");
        Scratch(root)
    }

    fn proc(&self) -> PathBuf {
        self.0.join("proc")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fill(path: &Path, bytes: usize) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, vec![0_u8; bytes]).expect("write");
}

fn tag(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir");
    std::fs::write(dir.join("CACHEDIR.TAG"), SIGNATURE).expect("tag");
}

fn folder_with(folder: &Path, build: &str) {
    fill(&folder.join("src/main.rs"), 100);
    fill(&folder.join(build).join("debug/x"), 3000);
    tag(&folder.join(build));
}

fn now() -> i64 {
    crate::verify::now_ms()
}

fn uid() -> u32 {
    spawn_host::process::current_uid()
}

fn claim(folder: &Path, objective: &str, build: &[&str], lease: Option<i64>) -> Claim {
    let claim = Claim {
        agent: "rev-g".into(),
        objective: objective.into(),
        created_ms: now() - HOUR_MS,
        lease_until_ms: lease.unwrap_or(now() - 1000),
        build: build.iter().map(ToString::to_string).collect(),
    };
    std::fs::write(folder.join(OWNER_FILE), format!("{}\n", claim.line())).expect("owner");
    claim
}

struct Fake<'a> {
    pid: u32,
    uid: u32,
    start: Option<u64>,
    comm: &'a str,
    cwd: Option<&'a Path>,
    fds: &'a [&'a Path],
    maps: &'a [&'a str],
}

impl Fake<'_> {
    fn readable(pid: u32, cwd: &Path) -> Fake<'_> {
        Fake {
            pid,
            uid: uid(),
            start: Some(5),
            comm: "sh",
            cwd: Some(cwd),
            fds: &[],
            maps: &[],
        }
    }

    fn unreadable(pid: u32, comm: &str, start: Option<u64>) -> Fake<'_> {
        Fake {
            pid,
            uid: uid(),
            start,
            comm,
            cwd: None,
            fds: &[],
            maps: &[],
        }
    }

    fn make(&self, proc: &Path) {
        let dir = proc.join(self.pid.to_string());
        std::fs::create_dir_all(dir.join("fd")).expect("mkdir");
        let u = self.uid;
        std::fs::write(
            dir.join("status"),
            format!("Name:\t{}\nUid:\t{u}\t{u}\t{u}\t{u}\n", self.comm),
        )
        .expect("status");
        let stat = self.start.map_or("garbage".into(), |s| {
            format!(
                "{} ({}) S{} {s} 0 0\n",
                self.pid,
                self.comm,
                " 0".repeat(18)
            )
        });
        std::fs::write(dir.join("stat"), stat).expect("stat");
        std::fs::write(dir.join("comm"), format!("{}\n", self.comm)).expect("comm");
        match self.cwd {
            Some(cwd) => std::os::unix::fs::symlink(cwd, dir.join("cwd")).expect("cwd"),
            None => std::fs::write(dir.join("cwd"), "").expect("cwd"),
        }
        std::os::unix::fs::symlink("/", dir.join("root")).expect("root");
        for (fd, path) in self.fds.iter().enumerate() {
            std::os::unix::fs::symlink(path, dir.join("fd").join(fd.to_string())).expect("fd");
        }
        let mut maps = String::new();
        for p in self.maps {
            use std::fmt::Write as _;
            let _ = writeln!(maps, "7f00-7f10 r-xp 00000000 fd:01 1234      {p}");
        }
        std::fs::write(dir.join("maps"), maps).expect("maps");
    }
}

fn none(_: Stage, _: &Path) {}

fn run_with(
    scratch: &Scratch,
    folders: &[(PathBuf, Claim)],
    workers: &[(PathBuf, Worker)],
    reread: &dyn Fn(&str) -> Result<Worker, String>,
    words: &[&str],
    hook: &dyn Fn(Stage, &Path),
) -> (Result<i32, String>, Vec<String>) {
    let words: Vec<String> = words.iter().map(ToString::to_string).collect();
    let parsed = args(&words).expect("args");
    let proc = scratch.proc();
    let inputs = Inputs {
        folders,
        landed: &[(1, 7), (1, 9)],
        workers,
        reread,
        proc_root: &proc,
        uid: uid(),
    };
    let mut lines = Vec::new();
    let res = sweep(&inputs, &parsed, hook, &mut |line| lines.push(line));
    (res, lines)
}

fn run(
    scratch: &Scratch,
    folders: &[(PathBuf, Claim)],
    words: &[&str],
    hook: &dyn Fn(Stage, &Path),
) -> (Result<i32, String>, Vec<String>) {
    run_with(
        scratch,
        folders,
        &[],
        &|_| Err("no store".into()),
        words,
        hook,
    )
}

fn digest_of(lines: &[String]) -> String {
    lines
        .iter()
        .find_map(|l| l.strip_prefix("digest\t"))
        .expect("digest")
        .to_string()
}

fn line_for<'a>(lines: &'a [String], path: &Path) -> &'a str {
    let field = format!("\t{}\t", path.display());
    lines
        .iter()
        .find(|l| l.contains(&field) && !l.starts_with("excused\t"))
        .unwrap_or_else(|| panic!("no line for {}: {lines:?}", path.display()))
}

fn listed_then_applied(
    scratch: &Scratch,
    folders: &[(PathBuf, Claim)],
    hook: &dyn Fn(Stage, &Path),
) -> (Vec<String>, Result<i32, String>, Vec<String>) {
    let (res, listed) = run(scratch, folders, &[], &none);
    assert_eq!(res, Ok(0), "{listed:?}");
    let d = digest_of(&listed);
    let (res, applied) = run(scratch, folders, &["--apply", "--expect-digest", &d], hook);
    (listed, res, applied)
}

fn mk_worker(agent: &str, id: i64, state: &str, live: bool) -> Worker {
    let session = format!("session_{}", agent.trim_start_matches("agent_"));
    Worker {
        agent: agent.into(),
        tasks: vec![WorkerTask {
            id,
            kind: "ephemeral".into(),
            state: state.into(),
            session: session.clone(),
            created_ms: now() - HOUR_MS,
        }],
        live: if live { vec![session] } else { Vec::new() },
    }
}

fn worker_ws(ws: &Path, agent: &str) -> PathBuf {
    let folder = ws.join(agent);
    folder_with(&folder, "target");
    fill(&ws.join(".transcripts").join(agent).join("s1.jsonl"), 500);
    folder
}

fn same(workers: &[(PathBuf, Worker)]) -> impl Fn(&str) -> Result<Worker, String> + '_ {
    move |agent| {
        workers
            .iter()
            .find(|(_, w)| w.agent == agent)
            .map(|(_, w)| w.clone())
            .ok_or_else(|| format!("no worker {agent}"))
    }
}

#[test]
fn claimed_folders_rules_landed_print_only_and_excused_matrix() {
    let scratch = Scratch::new("sweep-rules");
    let (s, outside) = (scratch.0.join("s"), scratch.0.join("outside"));
    fill(&outside.join("target/secret"), 9000);
    tag(&outside.join("target"));

    // All 7 FS keep rules + lease-running + not-landed + one eligible landed claim.
    fill(&s.join("notag/target/debug/x"), 3000);
    folder_with(&s.join("jsonl"), "target");
    fill(&s.join("jsonl/target/debug/session.jsonl"), 10);
    std::fs::create_dir_all(s.join("link")).expect("mkdir");
    std::os::unix::fs::symlink(&outside, s.join("link/x")).expect("symlink");
    fill(&s.join("file/target"), 10);
    std::fs::create_dir_all(s.join("gone")).expect("mkdir");
    folder_with(&s.join("odd"), "target");
    let mut odd = claim(&s.join("odd"), "1/007", &["target"], None);
    odd.build = vec!["../odd/target".into()];
    folder_with(&s.join("used"), "target");
    Fake::readable(4242, &s.join("used/target/debug")).make(&scratch.proc());
    assert_eq!(EXCUSED, ["(sd-pam)"]);
    Fake::unreadable(7, "(sd-pam)", Some(3)).make(&scratch.proc());
    folder_with(&s.join("go"), "a/target");
    folder_with(&s.join("lease"), "target");
    folder_with(&s.join("notl"), "target");

    let folders = vec![
        (
            s.join("notag"),
            claim(&s.join("notag"), "1/007", &["target"], None),
        ),
        (
            s.join("jsonl"),
            claim(&s.join("jsonl"), "1/007", &["target"], None),
        ),
        (
            s.join("link"),
            claim(&s.join("link"), "1/007", &["x/target"], None),
        ),
        (
            s.join("file"),
            claim(&s.join("file"), "1/007", &["target"], None),
        ),
        (
            s.join("gone"),
            claim(&s.join("gone"), "1/007", &["target"], None),
        ),
        (s.join("odd"), odd),
        (
            s.join("used"),
            claim(&s.join("used"), "1/007", &["target"], None),
        ),
        (
            s.join("go"),
            claim(&s.join("go"), "1/007", &["a/target"], None),
        ),
        (
            s.join("lease"),
            claim(
                &s.join("lease"),
                "1/009",
                &["target"],
                Some(now() + HOUR_MS),
            ),
        ),
        (
            s.join("notl"),
            claim(&s.join("notl"), "1/008", &["target"], None),
        ),
    ];

    let (listed, res, applied) = listed_then_applied(&scratch, &folders, &none);
    assert_eq!(res, Ok(0), "{applied:?}");
    assert_eq!(
        listed.first().map(String::as_str),
        Some("unreadable\t7:3\t(sd-pam)")
    );
    assert!(line_for(&listed, &s.join("go/a/target")).starts_with("would-remove\t"));
    for (rel, suffix) in [
        ("notag/target", ": no CACHEDIR.TAG"),
        ("jsonl/target", "is a transcript"),
        ("link/x/target", "is a symlink"),
        ("file/target", "is not a directory"),
        ("gone/target", ": not there"),
        ("odd/../odd/target", ": not a build path"),
        ("used/target", ": in use: process 4242's cwd"),
        ("lease/target", "rev-g 1/009: lease runs"),
        ("notl/target", "rev-g 1/008: not landed"),
    ] {
        assert!(line_for(&applied, &s.join(rel)).ends_with(suffix), "{rel}");
    }
    let bytes = 3000 + SIGNATURE.len();
    assert_eq!(
        applied.last().cloned(),
        Some(format!("removed 1 build path(s), {bytes} bytes"))
    );
    assert!(!s.join("go/a/target").exists() && s.join("go/src/main.rs").exists());
    assert!(s.join("go").join(OWNER_FILE).exists() && outside.join("target/secret").exists());
}

#[test]
fn toctou_hooks_swap_replace_growth_and_late_transcript_matrix() {
    // 1. Claim renewed/gone/remade or file grown/appended after Digested -> stays.
    type MutCase = (&'static str, fn(&Path, &Claim), &'static str);
    let mut_cases: &[MutCase] = &[
        (
            "renewed",
            |f, c| {
                let mut r = c.clone();
                r.lease_until_ms = now() + HOUR_MS;
                std::fs::write(f.join(OWNER_FILE), r.line()).expect("w");
            },
            ": its claim changed",
        ),
        (
            "gone",
            |f, _| std::fs::remove_file(f.join(OWNER_FILE)).expect("rm"),
            ": its claim changed",
        ),
        (
            "grown",
            |f, _| fill(&f.join("target/debug/new"), 1),
            ": changed since the list",
        ),
        (
            "appended",
            |f, _| {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(f.join("target/debug/x"))
                    .and_then(|mut h| h.write_all(b"more"))
                    .expect("app");
            },
            ": changed since the list",
        ),
    ];
    for (name, mutate, why) in mut_cases {
        let sc = Scratch::new(name);
        let go = sc.0.join("s/go");
        folder_with(&go, "target");
        let made = claim(&go, "1/007", &["target"], None);
        let (_, res, applied) =
            listed_then_applied(&sc, &[(go.clone(), made.clone())], &|st, _| {
                if st == Stage::Digested {
                    mutate(&go, &made);
                }
            });
        assert_eq!(res, Ok(0), "{name}");
        assert!(
            line_for(&applied, &go.join("target")).ends_with(why),
            "{name}: {applied:?}"
        );
        assert!(go.join("target/debug/x").exists(), "{name}");
    }

    // 2. Symlink swap at InUse protects outside target.
    let sc = Scratch::new("swap");
    let (go, outside) = (sc.0.join("s/go"), sc.0.join("outside"));
    fill(&outside.join("target/secret"), 3000);
    tag(&outside.join("target"));
    folder_with(&go, "x/target");
    let folders = vec![(go.clone(), claim(&go, "1/007", &["x/target"], None))];
    let (_, res, applied) = listed_then_applied(&sc, &folders, &|st, _| {
        if st == Stage::InUse {
            std::fs::rename(go.join("x"), go.join("x.judged")).expect("mv");
            std::os::unix::fs::symlink(&outside, go.join("x")).expect("ln");
        }
    });
    assert_eq!(res, Ok(0));
    assert!(line_for(&applied, &go.join("x/target")).ends_with(": its path changed"));
    assert!(outside.join("target/secret").exists());

    // 3. Replacement after Opened keeps replacement untouched; late transcript aborts removal.
    let sc2 = Scratch::new("a58");
    let go2 = sc2.0.join("s/go");
    folder_with(&go2, "target");
    let f2 = vec![(go2.clone(), claim(&go2, "1/007", &["target"], None))];
    let (_, res2, app2) = listed_then_applied(&sc2, &f2, &|st, _| {
        if st == Stage::Opened {
            std::fs::rename(go2.join("target"), go2.join("judged")).expect("mv");
            fill(&go2.join("target/sentinel"), 3000);
        }
    });
    assert_eq!(res2, Ok(1));
    assert!(line_for(&app2, &go2.join("target")).starts_with("failed\t"));
    assert!(go2.join("target/sentinel").exists());

    let sc3 = Scratch::new("late-jsonl");
    let go3 = sc3.0.join("s/go");
    folder_with(&go3, "target");
    let f3 = vec![(go3.clone(), claim(&go3, "1/007", &["target"], None))];
    let late = go3.join("target/debug/late.jsonl");
    let (_, res3, app3) = listed_then_applied(&sc3, &f3, &|st, _| {
        if st == Stage::Opened {
            fill(&late, 10);
        }
    });
    assert_eq!(res3, Ok(1));
    assert!(line_for(&app3, &go3.join("target")).contains("is a transcript: it is never removed"));
    assert!(late.exists());
}

#[test]
fn proc_proof_and_real_proc_open_file_matrix() {
    let sc = Scratch::new("proc-digest");
    let target = sc.0.join("s/go/target");
    let near = sc.0.join("s/go/target2");
    std::fs::create_dir_all(&target).expect("t");
    std::fs::create_dir_all(&near).expect("n");
    let proof_of = |fakes: &[Fake], excuses: &[(u32, u64)]| {
        let p = sc.0.join("proc-tmp");
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("p");
        std::fs::write(p.join("stat"), format!("btime {BTIME}\n")).expect("s");
        for f in fakes {
            f.make(&p);
        }
        in_use(
            &target,
            uid(),
            BTIME * 1000 + 1000,
            &snapshot(&p).expect("snap"),
            excuses,
        )
    };
    assert_eq!(
        proof_of(&[Fake::readable(10, &target.join("debug"))], &[]),
        Proof::Used("in use: process 10's cwd".into())
    );
    let del = format!("{}/debug/lib.so (deleted)", target.display());
    assert_eq!(
        proof_of(
            &[Fake {
                maps: &[del.as_str()],
                ..Fake::readable(11, Path::new("/"))
            }],
            &[]
        ),
        Proof::Used("in use: process 11's mapping".into())
    );
    assert_eq!(
        proof_of(&[Fake::readable(13, &near)], &[]),
        Proof::Free(Vec::new())
    );
    assert_eq!(
        proof_of(&[Fake::unreadable(20, "(sd-pam)", Some(50))], &[]),
        Proof::Free(vec![(20, "(sd-pam)".into())])
    );
    assert!(matches!(
        proof_of(&[Fake::unreadable(20, "(sd-pam)", Some(150))], &[]),
        Proof::Used(_)
    ));
    assert_eq!(
        proof_of(&[Fake::unreadable(21, "gpg-agent", Some(50))], &[(21, 50)]),
        Proof::Free(Vec::new())
    );
    assert_eq!(
        proof_of(
            &[Fake {
                uid: uid() + 1,
                ..Fake::unreadable(30, "py", Some(50))
            }],
            &[]
        ),
        Proof::Free(Vec::new())
    );
    assert!(under(
        Path::new("/a/target/x (deleted)"),
        Path::new("/a/target")
    ));
    assert!(!under(
        Path::new("/a/target2 (deleted)"),
        Path::new("/a/target")
    ));
    assert_eq!(mapped(b"7f00-7f10 rw-p 00000000 00:00 0      [heap]"), None);

    let fresh = sc.0.join("fresh");
    std::fs::create_dir_all(&fresh).expect("fresh");
    let _held = std::fs::File::create(fresh.join("held")).expect("open");
    let real = snapshot(Path::new("/proc")).expect("/proc");
    assert_eq!(
        in_use(&fresh, uid(), now(), &real, &[]),
        Proof::Used(format!(
            "in use: process {}'s open file",
            std::process::id()
        ))
    );
}

#[test]
fn digest_binding_replacement_and_cli_args_matrix() {
    let sc = Scratch::new("digest-cli");
    let go = sc.0.join("d/go");
    folder_with(&go, "target");
    let c = claim(&go, "1/007", &["target"], None);
    let folders = vec![(go.clone(), c)];
    Fake::unreadable(41, "python3", Some(10)).make(&sc.proc());
    let (_, listed) = run(&sc, &folders, &["--excuse", "41:10"], &none);
    let d1 = digest_of(&listed);
    let m_go = std::fs::metadata(&go).expect("m");
    let m_t = std::fs::metadata(go.join("target")).expect("mt");
    let line_c = std::fs::read_to_string(go.join(OWNER_FILE)).expect("c");
    let sha = super::hex(&sha2::Sha256::digest(line_c.trim_end().as_bytes()));
    assert!(line_for(&listed, &go.join("target")).contains(&format!(
        "ids {}:{},{}:{}\tclaim {sha}",
        m_go.dev(),
        m_go.ino(),
        m_t.dev(),
        m_t.ino()
    )));
    std::fs::rename(go.join("target"), go.join("kept")).expect("mv");
    fill(&go.join("target/debug/x"), 3000);
    tag(&go.join("target"));
    let (res, _) = run(
        &sc,
        &folders,
        &["--apply", "--expect-digest", &d1, "--excuse", "41:10"],
        &none,
    );
    assert!(res.expect_err("mismatch").contains("is not the one read"));
    assert!(run(&sc, &folders, &["--excuse", "41:99"], &none).0.is_err());

    let parse = |w: &[&str]| args(&w.iter().map(ToString::to_string).collect::<Vec<_>>());
    assert_eq!(parse(&[]), Ok(Args::default()));
    assert!(parse(&["--apply"]).is_err() && parse(&["--expect-digest", "ab"]).is_err());
    assert!(parse(&["--excuse", "7:3:1"]).is_err() && parse(&["--whatever"]).is_err());
    assert_eq!(
        parse(&[
            "--apply",
            "--expect-digest",
            "ab",
            "--excuse",
            "9:1",
            "--excuse",
            "7:3"
        ]),
        Ok(Args {
            excuses: vec![(7, 3), (9, 1)],
            expect: Some("ab".into())
        })
    );
}

#[test]
fn worker_targets_rules_reread_and_late_git_matrix() {
    let sc = Scratch::new("workers");
    let ws = sc.0.join("ws");
    let mut term = Vec::new();
    for (n, state) in TERMINAL.iter().enumerate() {
        let a = format!("agent_worker_done_{n}");
        let id = 500 + i64::try_from(n).unwrap();
        term.push((worker_ws(&ws, &a), mk_worker(&a, id, state, false)));
    }
    fill(&ws.join("agent_worker_bare/src/main.rs"), 1);
    folder_with(&ws.join("agent_resident_r"), "target");
    assert_eq!(worker_folders(&ws).len(), 3);
    let (_, listed) = run_with(&sc, &[], &term, &same(&term), &[], &none);
    let d = digest_of(&listed);
    let (res, applied) = run_with(
        &sc,
        &[],
        &term,
        &same(&term),
        &["--apply", "--expect-digest", &d],
        &none,
    );
    assert_eq!(res, Ok(0), "{applied:?}");
    for (folder, w) in &term {
        assert!(
            !folder.join("target").exists()
                && folder.join("src/main.rs").is_file()
                && ws
                    .join(".transcripts")
                    .join(&w.agent)
                    .join("s1.jsonl")
                    .is_file()
        );
    }

    let w_open = (
        worker_ws(&ws, "agent_worker_open"),
        mk_worker("agent_worker_open", 600, "delivered", false),
    );
    let w_live = (
        worker_ws(&ws, "agent_worker_live"),
        mk_worker("agent_worker_live", 601, "accepted", true),
    );
    let mut w_res_val = mk_worker("agent_worker_res", 602, "landed", false);
    w_res_val.tasks[0].kind = "resident".into();
    let w_res = (worker_ws(&ws, "agent_worker_res"), w_res_val);
    let w_git = (
        worker_ws(&ws, "agent_worker_git"),
        mk_worker("agent_worker_git", 603, "landed", false),
    );
    fill(&w_git.0.join("target/vendor/.git"), 40);
    let kept = vec![w_open, w_live, w_res, w_git];
    let (res, out) = run_with(&sc, &[], &kept, &same(&kept), &[], &none);
    assert_eq!(res, Ok(0));
    assert!(
        line_for(&out, &ws.join("agent_worker_open/target")).ends_with(": task 600 is delivered")
    );
    assert!(line_for(&out, &ws.join("agent_worker_live/target")).ends_with("still runs"));
    assert!(line_for(&out, &ws.join("agent_worker_res/target")).ends_with("not ephemeral"));
    assert!(line_for(&out, &ws.join("agent_worker_git/target")).ends_with("is a git repository's"));

    verify_worker_late_git_and_claim_dedup(&sc, &ws);
}

fn verify_worker_late_git_and_claim_dedup(sc: &Scratch, ws: &Path) {
    let w_late = (
        worker_ws(ws, "agent_worker_g"),
        mk_worker("agent_worker_g", 4, "landed", false),
    );
    let (_, l_before) = run_with(
        sc,
        &[],
        std::slice::from_ref(&w_late),
        &same(std::slice::from_ref(&w_late)),
        &[],
        &none,
    );
    let mut hidden_diff = w_late.1.clone();
    hidden_diff.tasks[0].created_ms += 1;
    let (_, l_after) = run_with(
        sc,
        &[],
        &[(w_late.0.clone(), hidden_diff)],
        &same(std::slice::from_ref(&w_late)),
        &[],
        &none,
    );
    assert_ne!(digest_of(&l_before), digest_of(&l_after));
    let late_git = w_late.0.join("target/debug/vendor/.git");
    let (res_git, out_git) = run_with(
        sc,
        &[],
        std::slice::from_ref(&w_late),
        &same(std::slice::from_ref(&w_late)),
        &["--apply", "--expect-digest", &digest_of(&l_before)],
        &|st, _| {
            if st == Stage::Opened {
                fill(&late_git.join("HEAD"), 7);
            }
        },
    );
    assert_eq!(res_git, Ok(1));
    assert!(
        late_git.join("HEAD").is_file()
            && line_for(&out_git, &w_late.0.join("target")).starts_with("failed\t")
    );

    let both_f = worker_ws(ws, "agent_worker_c");
    let (_, l_both) = run_with(
        sc,
        &[(both_f.clone(), claim(&both_f, "1/007", &["target"], None))],
        &[(
            both_f.clone(),
            mk_worker("agent_worker_c", 12, "landed", false),
        )],
        &|_| Err("unused".into()),
        &[],
        &none,
    );
    let field = format!("\t{}\t", both_f.join("target").display());
    assert_eq!(l_both.iter().filter(|l| l.contains(&field)).count(), 1);
}

#[test]
fn pg_session_runs_and_worker_of_contract() {
    use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, Source};
    use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
    use spawn_core::port::EventLog;

    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
    let schema = spawn_postgres::testing::TestSchema::new("sweep_runs");
    let store = spawn_postgres::PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("connect");
    let mut seq = 0;
    let mut append = |kind: EventKind| {
        seq += 1;
        store
            .append(NewEvent {
                agent_id: AgentId::new("agent_worker_r").unwrap(),
                session_id: SessionId::new("session_worker_r").unwrap(),
                execution_id: Some(ExecutionId::new("exec_worker_r_1").unwrap()),
                source: Source::Bridge,
                source_event_id: Some(format!("sweep-runs:{seq}")),
                kind,
            })
            .expect("append");
    };
    assert_eq!(session_runs(&store, "session_worker_r"), Ok(false));
    append(EventKind::ExecutionStarted {
        engine: ENGINE.into(),
        workspace: WorkspaceId::new("1:/workspaces/1").unwrap(),
        command_id: CommandId(1),
        fork: None,
        model: ModelProfile::Default,
        transcript_from: None,
        launch: None,
    });
    assert_eq!(session_runs(&store, "session_worker_r"), Ok(true));
    let facts = serde_json::json!({"missions": [{"id": 1, "tasks": [
        {"id": 1, "kind": "ephemeral", "agent_id": "agent_worker_r",
         "session_id": "session_worker_r", "state": "landed", "created_at_ms": 1},
    ]}]});
    let read = worker_of(&facts, "agent_worker_r", |s| session_runs(&store, s)).expect("read");
    assert_eq!(
        read.stays().as_deref(),
        Some("an execution of session_worker_r still runs")
    );
    append(EventKind::ExecutionEnded {
        cause: EndCause::Stopped,
        exit_code: None,
        signal: None,
        evidence: None,
    });
    assert_eq!(session_runs(&store, "session_worker_r"), Ok(false));
    assert!(session_runs(&store, "").is_err());
}
