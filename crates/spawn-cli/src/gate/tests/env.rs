#![cfg(test)]

use super::{FakeGate, PrivateDirectory, gate_env, withhold_owners_cluster, write_gate_env};
use std::path::Path;
use std::process::Command;

/// The file the integrator writes is read by the deploy (through
/// deploy/gate-env.sh, which deploy.sh sources) as exactly the
/// environment the integrator's gates get: the deploy's base-only gate
/// computes the same cache key from it.
#[test]
fn the_deploy_reads_the_integrators_gate_environment_from_its_file() {
    use std::os::unix::fs::PermissionsExt;
    let host = [
        ("PATH", "/home/o/.cargo/bin:/usr/bin:/bin"),
        ("HOME", "/home/o"),
        ("LANG", "C.UTF-8"),
        ("TMPDIR", "/var/tmp/spawn"),
        ("CARGO_HOME", "/home/o/.cargo"),
        ("RUSTUP_HOME", "/home/o/.rustup"),
        ("SPAWN_GATE_MIN_FREE_GB", "10"),
        ("SPAWN_GATE_JOBS", ""),
        ("SPAWN_GATE_PG_BIN", "/usr/lib/postgresql/16/bin"),
        (
            "SPAWN_TEST_DATABASE_URL",
            "postgres://gate:p%40ss@%2Fvar%2Frun%2Fpostgresql:5433/spawn_test",
        ),
        (
            "SPAWN_DATABASE_URL",
            "postgres://spawn:pw@127.0.0.1:15433/spawn",
        ),
        ("SPAWN_SERVE_TOKEN", "never-in-the-file"),
    ];
    let env = gate_env(|name| {
        host.iter()
            .find(|(known, _)| *known == name)
            .map(|(_, value)| (*value).to_string())
    });
    let directory = PrivateDirectory::create().expect("directory");
    let file = directory.path().join("gate-env");
    write_gate_env(&file, 4242, &env).expect("written");
    let mode = std::fs::metadata(&file)
        .expect("the file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let bytes = std::fs::read(&file).expect("read");
    assert!(bytes.starts_with(b"SPAWN_INTEGRATE_PID=4242\0"));
    let text = String::from_utf8(bytes).expect("utf-8");
    assert!(!text.contains("never-in-the-file") && !text.contains("15433"));
    // Written whole: nothing staged is left beside it.
    let names: Vec<_> = std::fs::read_dir(directory.path())
        .expect("list")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(names, ["gate-env"]);

    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/gate-env.sh");
    let output = Command::new("bash")
        .arg("-c")
        .arg(
            r#"set -eu; . "$1"; keep=(); own=""; test_url=""; home=""
                gate_env_read "$2"
                printf '%s\0' "${keep[@]}" "own=$own" "test_url=$test_url" "home=$home""#,
        )
        .arg("bash")
        .arg(&helper)
        .arg(&file)
        .output()
        .expect("bash runs");
    assert!(output.status.success(), "{output:?}");
    let read: Vec<String> = String::from_utf8(output.stdout)
        .expect("utf-8")
        .split_terminator('\0')
        .map(str::to_string)
        .collect();
    let mut expected: Vec<String> = env
        .iter()
        .filter(|(name, _)| name != "SPAWN_TEST_DATABASE_URL")
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    expected.push("own=/usr/lib/postgresql/16/bin".to_string());
    expected.push(format!(
        "test_url={}",
        "postgres://gate:p%40ss@%2Fvar%2Frun%2Fpostgresql:5433/spawn_test"
    ));
    expected.push("home=/home/o".to_string());
    assert_eq!(read, expected);
    // An empty value is not the gate's (gate_env drops it), nor the
    // deploy's any more.
    assert!(
        !read
            .iter()
            .any(|assignment| assignment == "SPAWN_GATE_JOBS=")
    );

    // Written again by the next integrator: replaced whole.
    write_gate_env(&file, 4343, &env[..1]).expect("rewritten");
    let bytes = std::fs::read(&file).expect("read");
    assert_eq!(
        bytes,
        format!("SPAWN_INTEGRATE_PID=4343\0{}={}\0", env[0].0, env[0].1).into_bytes()
    );
}

#[test]
fn the_gate_sees_only_the_environment_it_is_given() {
    // Cargo sets CARGO_PKG_NAME for this test process; the gate must not
    // inherit it, nor anything else.
    assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
    let gate = FakeGate::new(
        "if [ -n \"${CARGO_PKG_NAME-}\" ] || [ -n \"${SPAWN_DATABASE_URL-}\" ] \
             || [ \"$SPAWN_TEST_DATABASE_URL\" != postgres://t@127.0.0.1:15434/spawn_test ]; then\n\
             echo '{\"verdict\":\"rejected\",\"reason\":\"leak\"}' >\"$SPAWN_GATE_VERDICT\"\n\
         else\n\
             echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n\
         fi\n",
    );
    let lookup = |name: &str| match name {
        "PATH" => Some("/usr/bin:/bin".to_string()),
        "SPAWN_TEST_DATABASE_URL" => Some("postgres://t@127.0.0.1:15434/spawn_test".to_string()),
        "SPAWN_DATABASE_URL" => Some("postgres://o@127.0.0.1:15433/spawn".to_string()),
        _ => None,
    };
    let env = gate_env(lookup);
    let verdict = gate.judge(&env).expect("verdict");
    assert!(verdict.accepted, "{}", verdict.reason);
}

#[test]
fn the_allowlist_passes_what_gate_sh_reads_and_nothing_else() {
    let lookup = |name: &str| match name {
        "PATH" | "HOME" | "LANG" | "TMPDIR" | "CARGO_HOME" | "RUSTUP_HOME" => {
            Some(format!("{name}-value"))
        }
        "SPAWN_TEST_DATABASE_URL" => Some("postgres://t:p@127.0.0.1:15434/spawn_test".into()),
        "SPAWN_GATE_MIN_FREE_GB" => Some("10".into()),
        "SPAWN_GATE_JOBS" => Some("4".into()),
        "SPAWN_GATE_HOST_JOBS" => Some("2".into()),
        "SPAWN_GATE_BUILD_JOBS" => Some("3".into()),
        "SPAWN_GATE_SLOT_PRIORITY" => Some("low".into()),
        "SPAWN_GATE_PG_IMAGE" => Some("postgres:16-alpine".into()),
        "SPAWN_GATE_PG_BIN" => Some("/usr/lib/postgresql/16/bin".into()),
        "SPAWN_GATE_BIN" => Some("/tmp/spawn-gate-pin/spawn-gate".into()),
        "SUPPLY_PA_DEPS" => Some("/home/o/.local/share/spawn-rsi/deps/supply-pa/current".into()),
        "SPAWN_DATABASE_URL" => Some("postgres://o:p@127.0.0.1:15433/spawn".into()),
        "SPAWN_JUDGE_URL" | "http_proxy" | "SSH_AUTH_SOCK" => Some("secret".into()),
        _ => None,
    };
    let env = gate_env(lookup);
    let names: Vec<&str> = env.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "PATH",
            "HOME",
            "LANG",
            "TMPDIR",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "SPAWN_TEST_DATABASE_URL",
            "SPAWN_GATE_MIN_FREE_GB",
            "SPAWN_GATE_JOBS",
            "SPAWN_GATE_HOST_JOBS",
            "SPAWN_GATE_BUILD_JOBS",
            "SPAWN_GATE_PG_IMAGE",
            "SPAWN_GATE_PG_BIN",
            "SPAWN_GATE_BIN",
            "SUPPLY_PA_DEPS"
        ]
    );
    let unset = |name: &str| (name == "PATH").then(|| "/usr/bin".to_string());
    assert_eq!(gate_env(unset).len(), 1, "unset names are left out");
}

#[test]
fn gate_env_forwards_spawn_gate_bin_when_set() {
    // The nested bwrap chain: the outer gate.sh pins its resolved binary at
    // the fixed /tmp path and exports SPAWN_GATE_BIN; the inner
    // `spawn integrate` -> gate.sh must receive that exact path even though
    // the sandbox masks $HOME with an empty tmpfs.
    let lookup = |name: &str| match name {
        "SPAWN_GATE_BIN" => Some("/tmp/spawn-gate-pin/spawn-gate".to_string()),
        _ => None,
    };
    let env = gate_env(lookup);
    assert_eq!(
        env.iter().find(|(name, _)| name == "SPAWN_GATE_BIN"),
        Some(&(
            "SPAWN_GATE_BIN".to_string(),
            "/tmp/spawn-gate-pin/spawn-gate".to_string()
        ))
    );
    // An empty value is not forwarded.
    let empty = gate_env(|name| (name == "SPAWN_GATE_BIN").then(String::new));
    assert!(
        !empty.iter().any(|(name, _)| name == "SPAWN_GATE_BIN"),
        "empty SPAWN_GATE_BIN must be dropped"
    );
}

#[test]
fn a_test_database_that_is_the_owners_is_withheld() {
    let lookup = |name: &str| match name {
        "SPAWN_TEST_DATABASE_URL" => Some("postgres://other:pw@127.0.0.1:15433/spawn".into()),
        "SPAWN_DATABASE_URL" => {
            Some("postgres://owner:pw@127.0.0.1:15433/spawn?sslmode=disable".into())
        }
        _ => None,
    };
    let env = gate_env(lookup);
    assert!(
        env.iter()
            .all(|(name, _)| name != "SPAWN_TEST_DATABASE_URL")
    );
}

/// Whether the test URL reaches the gate, next to this owner URL.
fn passed(owner: &str, test: &str) -> bool {
    let lookup = |name: &str| match name {
        "SPAWN_TEST_DATABASE_URL" => Some(test.to_string()),
        "SPAWN_DATABASE_URL" => Some(owner.to_string()),
        _ => None,
    };
    gate_env(lookup)
        .iter()
        .any(|(name, _)| name == "SPAWN_TEST_DATABASE_URL")
}

#[test]
fn a_test_database_on_the_owners_cluster_is_withheld_whatever_its_name() {
    let owner = "postgres://owner:pw@127.0.0.1:15433/spawn";
    // The reviewer's case: another database on the same cluster.
    assert!(!passed(
        owner,
        "postgres://postgres:pw@127.0.0.1:15433/spawn_test"
    ));
    assert!(!passed(
        owner,
        "postgres://postgres:pw@localhost:15433/other"
    ));
    assert!(!passed(
        "postgres://owner:pw@[::1]:15433/spawn",
        "postgres://t:pw@127.0.0.1:15433/x"
    ));
    assert!(passed(
        owner,
        "postgres://postgres:pw@127.0.0.1:15434/spawn_test"
    ));
    assert!(passed(
        owner,
        "postgres://postgres:pw@%2Fhome%2Fu%2Fsock/spawn_test"
    ));
    // Default ports compare equal.
    assert!(!passed(
        "postgres://o:pw@db.local/spawn",
        "postgres://t:pw@db.local:5432/spawn_test"
    ));
}

#[test]
fn a_test_database_on_the_owners_socket_is_withheld() {
    let owner = "postgres://owner:pw@%2Fhome%2Fu%2Fsock/spawn";
    assert!(!passed(
        owner,
        "postgres://postgres:pw@%2Fhome%2Fu%2Fsock/spawn_test"
    ));
    assert!(!passed(
        owner,
        "postgres://postgres:pw@%2fhome%2fu%2fsock%2F/x"
    ));
    assert!(passed(
        owner,
        "postgres://postgres:pw@%2Fhome%2Fu%2Fother/spawn_test"
    ));
}

fn with_test_url(test: &str) -> Vec<(String, String)> {
    vec![
        ("PATH".to_string(), "/usr/bin".to_string()),
        ("SPAWN_TEST_DATABASE_URL".to_string(), test.to_string()),
    ]
}

/// Identities by URL, as two servers would answer: the live server
/// under four spellings, the test server, and one that is down.
fn servers(url: &str) -> Result<String, String> {
    match url {
        "postgres://o:pw@127.0.0.1:15433/spawn"
        | "postgres://t:pw@%2Fvar%2Frun%2Flive/spawn_test"
        | "postgres://t:pw@127.0.0.2:15433/spawn_test"
        | "postgres://t:pw@myhost:15433/spawn_test" => Ok("7703".to_string()),
        "postgres://t:pw@%2Fhome%2Fu%2Ftest-sock/spawn_test" => Ok("7704".to_string()),
        _ => Err("connection refused".to_string()),
    }
}

fn kept(owner: Option<&str>, test: &str) -> (bool, Option<String>) {
    let (env, warning) = withhold_owners_cluster(&with_test_url(test), owner, servers);
    assert!(env.iter().any(|(name, _)| name == "PATH"), "the rest stays");
    (
        env.iter()
            .any(|(name, _)| name == "SPAWN_TEST_DATABASE_URL"),
        warning,
    )
}

#[test]
fn the_test_url_stays_only_for_another_server() {
    let owner = Some("postgres://o:pw@127.0.0.1:15433/spawn");
    assert_eq!(
        kept(owner, "postgres://t:pw@%2Fhome%2Fu%2Ftest-sock/spawn_test"),
        (true, None)
    );
    // The live server over its socket, 127.0.0.2, a hostname: one
    // identity, so withheld, though the text names another cluster.
    for spelling in [
        "postgres://t:pw@%2Fvar%2Frun%2Flive/spawn_test",
        "postgres://t:pw@127.0.0.2:15433/spawn_test",
        "postgres://t:pw@myhost:15433/spawn_test",
    ] {
        let (passed, warning) = kept(owner, spelling);
        assert!(!passed, "{spelling} reaches the owner's server");
        assert!(warning.is_some_and(|w| w.contains("owner's server")));
    }
}

#[test]
fn an_unreadable_identity_withholds_the_test_url() {
    let owner = Some("postgres://o:pw@127.0.0.1:15433/spawn");
    let (passed, warning) = kept(owner, "postgres://t:pw@%2Fdown/spawn_test");
    assert!(!passed);
    assert!(warning.is_some_and(|w| w.contains("test server")));
    let (passed, warning) = kept(
        Some("postgres://o:pw@%2Fdown/spawn"),
        "postgres://t:pw@%2Fhome%2Fu%2Ftest-sock/spawn_test",
    );
    assert!(!passed);
    assert!(warning.is_some_and(|w| w.contains("owner's server")));
    let (passed, _) = kept(None, "postgres://t:pw@%2Fhome%2Fu%2Ftest-sock/spawn_test");
    assert!(!passed, "no owner URL to compare with");
}

#[test]
fn no_test_url_asks_no_server() {
    let env = vec![("PATH".to_string(), "/usr/bin".to_string())];
    let (kept, warning) = withhold_owners_cluster(&env, None, |_| panic!("no connection"));
    assert_eq!(kept, env);
    assert!(warning.is_none());
}
