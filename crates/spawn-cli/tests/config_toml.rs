//! Contract tests for `toml_parser`, `config_file` (`SpawnConfig`, `SecretRef`,
//! `SecretString`, env resolution, redaction), and `spawn config` / `spawn doctor` / `--config` CLI.

#![allow(clippy::disallowed_methods)]

#[path = "../src/toml_parser.rs"]
mod toml_parser;

#[path = "../src/config_file.rs"]
mod config_file;

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};
use std::thread;

use common::Scratch as TempDir;
use config_file::{
    ConfigOrigin, SecretRef, SecretString, SpawnConfig, WorkspaceBackend, effective_json_with,
    redact_env_entries, resolve_env_entries_with,
};
use serde_json::{Value, json};

fn temp_dir(prefix: &str) -> TempDir {
    TempDir::new("cfg-test", prefix)
}

fn spawn_bin(args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .envs(extra_env.iter().copied())
        .output()
        .expect("run spawn binary")
}

fn env_as_map(entries: Vec<(String, String)>) -> BTreeMap<String, String> {
    entries.into_iter().collect()
}

#[test]
fn toml_parser_valid_syntax_errors_and_depth_limit() {
    let doc = r#"
# Top comment
title = "spawn\t\"v2\"\n\\ok\u0041" # trailing
raw = 'C:\no\escapes\#here'
count = 1_000_000
neg = -42
hex = 0xdead_beef
oct = 0o755
bin = 0b1010_0101
ratio = 12.75_25
exp = -2.5e-3
flag_t = true
multi_arr = ["alpha", 'beta', { k = 1, v = "x" }]
inline = { a = 1, nested = { ok = true } }
[section]
dotted.inner = 99
[parent.child]
x = 1
[parent]
y = 2
[[items]]
name = "first"
[items.meta]
weight = 10
[[items]]
name = "second"
[[items.sub]]
id = 101
["a.b".'c d']
text = """
hello \
  world"""
lit = '''
line1
line2'''
"#;
    let val = toml_parser::parse(doc).expect("valid TOML");
    assert_eq!(val["title"], json!("spawn\t\"v2\"\n\\okA"));
    assert_eq!(val["raw"], json!("C:\\no\\escapes\\#here"));
    assert_eq!(
        (
            &val["count"],
            &val["neg"],
            &val["hex"],
            &val["oct"],
            &val["bin"]
        ),
        (
            &json!(1_000_000),
            &json!(-42),
            &json!(0xdead_beef_i64),
            &json!(0o755),
            &json!(0b1010_0101)
        )
    );
    assert_eq!(
        (&val["ratio"], &val["exp"], &val["flag_t"]),
        (&json!(12.7525), &json!(-0.0025), &json!(true))
    );
    assert_eq!(val["parent"], json!({"y": 2, "child": {"x": 1}}));
    assert_eq!(val["items"][0]["meta"]["weight"], json!(10));
    assert_eq!(val["items"][1]["sub"][0]["id"], json!(101));
    assert_eq!(
        (&val["a.b"]["c d"]["text"], &val["a.b"]["c d"]["lit"]),
        (&json!("hello world"), &json!("line1\nline2"))
    );

    for (input, line, col, needle) in [
        ("a = 1\na = 2\n", 2, 1, "duplicate key"),
        ("[sec]\na = 1\n[sec]\nb = 2\n", 3, 1, "duplicate table"),
        ("a.b = 1\n[a]\nc = 2\n", 2, 1, "dotted"),
        ("a = { x = 1 }\n[a.y]\nz = 2\n", 2, 1, "inline"),
        ("x = { a = 1, }\n", 1, 14, "trailing comma"),
        ("x = \"bad\\q\"\n", 1, 9, "escape"),
        ("x = 01\n", 1, 5, "leading zero"),
        ("[unclosed\n", 1, 10, "expected ']'"),
        ("missing_eq 123\n", 1, 12, "expected '='"),
    ] {
        let err = toml_parser::parse(input).unwrap_err();
        assert_eq!((err.line, err.col), (line, col), "{input:?}: {err}");
        assert!(err.to_string().to_lowercase().contains(needle), "{err}");
    }
    assert!(toml_parser::parse(&format!("a = {}1{}", "[".repeat(16), "]".repeat(16))).is_ok());
    assert!(
        toml_parser::parse(&format!("a = {}1{}", "[".repeat(70), "]".repeat(70)))
            .unwrap_err()
            .message
            .contains("depth")
    );
    assert!(
        toml_parser::parse(&format!("t = {}1{}", "{ a = ".repeat(70), " }".repeat(70)))
            .unwrap_err()
            .message
            .contains("depth")
    );
}

#[test]
fn toml_parser_rejects_unbounded_dotted_key_and_header_depth() {
    let deep = vec!["a"; 100_000].join(".");
    for input in [
        format!("{deep} = 1"),
        format!("[{deep}]"),
        format!("[[{deep}]]"),
        format!("x = {{ {deep} = 1 }}"),
    ] {
        let err = toml_parser::parse(&input).unwrap_err();
        assert!(err.message.contains("maximum nesting depth"), "{err}");
    }
}

#[test]
fn database_host_validation_and_query_redaction_cover_unsafe_forms() {
    let cfg = |host: &str| {
        format!(
            "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[database]\nhost = {}\nname = \"n\"\nuser = \"u\"\n",
            serde_json::to_string(host).unwrap()
        )
    };
    for ok in [
        "127.0.0.1",
        "db.internal",
        "::1",
        "[::1]",
        "/var/run/postgresql",
    ] {
        assert!(parse_cfg(&cfg(ok)).is_ok(), "valid host {ok:?}");
    }
    for bad in [
        "db@host",
        "db/host",
        "db?x",
        "db#x",
        "db\\x",
        "db host",
        "db\thost",
        "db:bad",
        "http://db",
    ] {
        let err = parse_cfg(&cfg(bad)).unwrap_err();
        assert!(err.contains("[database].host"), "{bad:?}: {err}");
    }

    let base = parse_cfg("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n").unwrap();
    let url = "postgres://user:SecPass@db.local:5432/spawn?sslpassword=SslPw1&passfile=PassFile2&sslkey=Key3&options=Opt4&user=keep&api_key=Api5&token=Tok6&secret=Sec7";
    let out = redact_env_entries(&base, vec![("SPAWN_DATABASE_URL".into(), url.into())]);
    let red = &out["SPAWN_DATABASE_URL"];
    assert_eq!(
        red,
        "postgres://user:***@db.local:5432/spawn?sslpassword=***&passfile=***&sslkey=***&options=***&user=keep&api_key=***&token=***&secret=***"
    );
    for secret in [
        "SecPass",
        "SslPw1",
        "PassFile2",
        "Key3",
        "Opt4",
        "Api5",
        "Tok6",
        "Sec7",
    ] {
        assert!(!red.contains(secret), "{secret}: {red}");
    }
    let no_ui = redact_env_entries(
        &base,
        vec![(
            "SPAWN_DATABASE_URL".into(),
            "postgres://db.local/spawn?sslpassword=SslPw9&options=Opt9".into(),
        )],
    );
    assert_eq!(
        no_ui["SPAWN_DATABASE_URL"],
        "postgres://db.local/spawn?sslpassword=***&options=***"
    );
}

fn parse_cfg(s: &str) -> Result<SpawnConfig, String> {
    SpawnConfig::from_toml_str_with(s, &|_| None)
}

#[test]
fn spawn_config_validation_rejections_matrix() {
    assert!(
        parse_cfg("schema_version = 2\n[instance]\ndata_dir = \"/srv/spawn\"\n")
            .unwrap_err()
            .contains("schema_version")
    );
    for unk in [
        "schema_version = 1\nsurprise = true\n[instance]\ndata_dir = \"/srv/spawn\"\n",
        "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[sandbox]\nextra = 1\n",
        "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[[sandbox.writable_mounts]]\nhost = \"/srv/x\"\nmode = \"rw\"\nextra = \"no\"\n",
        "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[storage.d6]\nunknown = true\n",
    ] {
        assert!(
            parse_cfg(unk).unwrap_err().contains("unknown field"),
            "{unk}"
        );
    }
    for plain in [
        "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[database]\nurl = \"postgres://u:p@127.0.0.1/d\"\n",
        "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[database]\nhost = \"127.0.0.1\"\nname = \"s\"\nuser = \"s\"\npassword = \"plain\"\n",
        "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[server]\nauth = \"token\"\ntoken = \"plain\"\n",
    ] {
        let err = parse_cfg(plain).unwrap_err();
        assert!(
            err.contains("from_env") && err.contains("never plaintext"),
            "{err}"
        );
    }
    for bad in [
        "relative/dir",
        "/",
        "/tmp",
        "/var/lib",
        "/srv/spawn/../other",
    ] {
        assert!(
            parse_cfg(&format!(
                "schema_version = 1\n[instance]\ndata_dir = \"{bad}\"\n"
            ))
            .unwrap_err()
            .contains("data_dir")
        );
    }
    for bad in [0usize, 65] {
        assert!(parse_cfg(&format!("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[terminal]\nshards = {bad}\n")).unwrap_err().contains("shards"));
    }
    assert_eq!(
        parse_cfg(
            "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[terminal]\nshards = 16\n"
        )
        .unwrap()
        .terminal
        .shards,
        Some(16)
    );
    assert!(parse_cfg("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[sandbox]\nauto_approve = \"safe\"\n").unwrap_err().contains("auto_approve"));
}

#[test]
fn spawn_config_d6_projection_and_failover_bounds() {
    assert_eq!(
        (
            WorkspaceBackend::default(),
            WorkspaceBackend::D6.name(),
            WorkspaceBackend::parse("d6")
        ),
        (WorkspaceBackend::D6, "d6", Some(WorkspaceBackend::D6))
    );
    for retired in ["git", "auto", "d6-shadow", "cow", "overlay", " git "] {
        let err = parse_cfg(&format!("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[storage]\nworkspace_backend = \"{retired}\"\n")).unwrap_err();
        assert!(
            err.contains("retired") && err.contains("d6"),
            "{retired}: {err}"
        );
    }
    assert_eq!(parse_cfg("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[storage]\nworkspace_backend = \" d6 \"\n").unwrap().storage.workspace_backend, Some(WorkspaceBackend::D6));
    for (k, v) in [
        ("cas_dir", "rel/cas"),
        ("cas_dir", "/tmp"),
        ("tmpfs_root", "/dev"),
        ("tmpfs_budget_mb", "0"),
    ] {
        let val = if k == "tmpfs_budget_mb" {
            v.to_string()
        } else {
            format!("\"{v}\"")
        };
        assert!(parse_cfg(&format!("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[storage.d6]\n{k} = {val}\n")).is_err());
    }
    let d6_cfg = parse_cfg("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn-d6\"\n[storage]\nworkspace_backend = \"d6\"\n[storage.d6]\ncas_dir = \"/var/lib/spawn/d6-cas\"\ntmpfs_root = \"/dev/shm/spawn-d6-l1\"\ntmpfs_budget_mb = 4096\n").unwrap();
    let d6_env = env_as_map(resolve_env_entries_with(&d6_cfg, &|_| None).unwrap());
    assert_eq!(
        (
            d6_env["SPAWN_D6_CAS_DIR"].as_str(),
            d6_env["SPAWN_D6_TMPFS_BUDGET_MB"].as_str()
        ),
        ("/var/lib/spawn/d6-cas", "4096")
    );

    let adv = parse_cfg("schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[advanced]\nnode_v1_lost_secs = 15\nnode_lease_ttl_secs = 20\nnode_lease_grace_secs = 10\n").unwrap();
    let adv_env = env_as_map(resolve_env_entries_with(&adv, &|_| None).unwrap());
    assert!(
        !adv_env.contains_key("SPAWN_NODE_LOST_SECS") && adv_env["SPAWN_NODE_V1_LOST_SECS"] == "15"
    );
    for (f, v) in [
        ("node_lost_secs", 60),
        ("node_v1_lost_secs", 9),
        ("node_lease_ttl_secs", 14),
        ("node_lease_grace_secs", 4),
    ] {
        assert!(
            parse_cfg(&format!(
                "schema_version = 1\n[instance]\ndata_dir = \"/srv/spawn\"\n[advanced]\n{f} = {v}\n"
            ))
            .is_err()
        );
    }
}

trait NoDisp {
    fn has(&self) -> bool {
        false
    }
}
trait NoSer {
    fn has(&self) -> bool {
        false
    }
}
trait NoEq {
    fn has(&self) -> bool {
        false
    }
}
struct CheckDisp<T>(std::marker::PhantomData<T>);
struct CheckSer<T>(std::marker::PhantomData<T>);
struct CheckEq<T>(std::marker::PhantomData<T>);
impl<T> NoDisp for CheckDisp<T> {}
impl<T: std::fmt::Display> CheckDisp<T> {
    fn has(&self) -> bool {
        let _ = &self.0;
        true
    }
}
impl<T> NoSer for CheckSer<T> {}
impl<T: serde::Serialize> CheckSer<T> {
    fn has(&self) -> bool {
        let _ = &self.0;
        true
    }
}
impl<T> NoEq for CheckEq<T> {}
impl<T: PartialEq> CheckEq<T> {
    fn has(&self) -> bool {
        let _ = &self.0;
        true
    }
}

#[test]
fn spawn_config_env_projection_and_redaction() {
    let dir = temp_dir("resolve-full");
    let (pw, tok, bin, data) = (
        dir.as_path().join("pg.pw"),
        dir.as_path().join("serve.tok"),
        dir.as_path().join("bin"),
        dir.as_path().join("data"),
    );
    fs::write(&pw, "S3cr3tPgPass!\r\n").unwrap();
    fs::set_permissions(&pw, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&tok, "Tok3nValueXYZ\n").unwrap();
    fs::set_permissions(&tok, fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("spawn-hc"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(bin.join("spawn-hc"), fs::Permissions::from_mode(0o755)).unwrap();

    let toml = format!(
        "schema_version = 1\n[instance]\nname = \"alpha\"\ndata_dir = \"{}\"\ndefault_repo = \"/srv/repos/main.git\"\n\
         [database]\nhost = \"db.internal\"\nport = 5433\nname = \"spawn_prod\"\nuser = \"spawn_user\"\npassword = {{ from_file = \"{}\" }}\n\
         [server]\nlisten = \"127.0.0.1:9090\"\nauth = \"local-open\"\ntoken = {{ from_file = \"{}\" }}\nweb_dir = \"/srv/spawn/web\"\n\
         [storage]\nworkspace_backend = \"d6\"\ncanonical_mount = \"/workspace\"\nmax_checkpoint_file_mb = 250\n\
         [terminal]\nbackend = \"herdr\"\nshards = 16\ntoolchain_paths = [\"{}\"]\n\
         [network]\nhttp_proxy = \"http://127.0.0.1:3128\"\nhttps_proxy = \"http://127.0.0.1:3129\"\nno_proxy = [\"localhost\", \".internal\"]\n\
         [sandbox]\nmode = \"container\"\nhome_isolation = \"whitelist\"\nauto_approve = \"startup\"\ninherit_host = \"auto\"\ninherit_host_paths = [\"/opt/tools\", \"~/.local/sdk\"]\n\
         [[sandbox.writable_mounts]]\nhost = \"/srv/cache\"\nmode = \"rw\"\n[[sandbox.writable_mounts]]\nhost = \"/srv/models\"\nmode = \"ro\"\n\
         [engines.claude]\nenabled = true\nconfig_dir = \"~/.claude-spawn\"\nsandbox = true\n\
         [engines.agy]\nenabled = true\ndefault_model = \"gemini-2.5-pro\"\nauth_source = \"~/.gemini/antigravity-cli\"\nisolate_workers = true\nisolate_brain = true\n\
         [advanced]\nloop_interval_ms = 250\nscreen_quiet_ms = 400\nmessage_taken_secs = 90\n",
        data.display(),
        pw.display(),
        tok.display(),
        bin.display()
    );
    let cfg = SpawnConfig::from_toml_str_with(&toml, &|_| None).expect("parse full");
    let lookup = |k: &str| match k {
        "HOME" => Some("/home/alice".into()),
        "PATH" => Some("/usr/bin:/bin".into()),
        _ => None,
    };
    let env = env_as_map(resolve_env_entries_with(&cfg, &lookup).expect("resolve"));
    assert_eq!(
        env["SPAWN_DATABASE_URL"],
        "postgres://spawn_user:S3cr3tPgPass%21@db.internal:5433/spawn_prod"
    );
    assert_eq!(
        (
            env["SPAWN_ENGINES"].as_str(),
            env["SPAWN_ENGINE_VIEW"].as_str(),
            env["SPAWN_CLAUDE_SANDBOX"].as_str()
        ),
        ("claude,agy", "container", "1")
    );
    assert_eq!(
        env["SPAWN_SANDBOX_INHERIT_HOST_PATHS"],
        "/opt/tools,/home/alice/.local/sdk"
    );
    assert_eq!(
        env["SPAWN_ENGINE_VIEW_WRITABLE"],
        "/srv/cache,/srv/models:ro"
    );
    assert_eq!(
        env["SPAWN_HERDR_CORE_PROGRAM"],
        bin.join("spawn-hc").display().to_string()
    );

    let eff = effective_json_with(&cfg, &lookup).expect("effective");
    assert!(
        !eff.to_string().contains("S3cr3tPgPass") && !eff.to_string().contains("Tok3nValueXYZ")
    );
    assert_eq!(
        eff["env"]["SPAWN_DATABASE_URL"],
        json!("postgres://spawn_user:***@db.internal:5433/spawn_prod")
    );
    assert_eq!(eff["env"]["SPAWN_SERVE_TOKEN"], json!("***"));
    assert_eq!(
        (
            &eff["origins"]["database"],
            &eff["origins"]["database.password"]
        ),
        (&json!("file"), &json!("credential"))
    );
}

#[test]
fn proxy_redaction_secret_string_guards_and_cli_entrypoints() {
    assert!(parse_cfg("schema_version = 1\n[instance]\ndata_dir = \"/srv/s\"\n[network]\nhttp_proxy = \"http://a:P@proxy:3128\"\n").is_err());
    let mut pcfg = parse_cfg("schema_version = 1\n[instance]\ndata_dir = \"/srv/s\"\n").unwrap();
    pcfg.network.http_proxy = Some("http://proxy.local:3128?password=QueryPass99".into());
    let peff = effective_json_with(&pcfg, &|_| None).unwrap();
    assert!(
        !peff.to_string().contains("QueryPass99")
            && peff["env"]["http_proxy"] == json!("http://proxy.local:3128?password=***")
    );

    assert!(
        CheckDisp::<String>(std::marker::PhantomData).has()
            && !CheckDisp::<SecretString>(std::marker::PhantomData).has()
    );
    assert!(
        CheckSer::<String>(std::marker::PhantomData).has()
            && !CheckSer::<SecretString>(std::marker::PhantomData).has()
    );
    assert!(
        CheckEq::<String>(std::marker::PhantomData).has()
            && !CheckEq::<SecretString>(std::marker::PhantomData).has()
    );
    let sec = SecretRef::FromEnv {
        from_env: "K".into(),
    }
    .resolve_secret_with(&|k| (k == "K").then(|| "Sens123".into()))
    .unwrap();
    assert_eq!(
        (
            format!("{sec:?}"),
            sec.expose_secret(),
            ConfigOrigin::Credential.as_str()
        ),
        ("[REDACTED]".into(), "Sens123", "credential")
    );

    assert!(config_file::MIN_GIT >= (2, 43));
    assert!(config_file::CONFIG_USAGE.contains("spawn config check"));
    assert!(config_file::DOCTOR_USAGE.contains("spawn doctor"));
    let dir = temp_dir("cli-entrypoints");
    let missing = dir.as_path().join("missing-spawn.toml");
    let missing_s = missing.display().to_string();
    assert!(
        config_file::config_command(
            None,
            &["check".into(), "--config".into(), missing_s.clone()],
            &|_| None
        )
        .is_err()
    );
    assert!(
        config_file::doctor_command(
            None,
            &["--config".into(), missing_s, "--json".into()],
            &|_| None
        )
        .is_err()
    );
    assert!(
        config_file::exec_with_config(&missing, "status", &[], "SPAWN_CONFIG_APPLIED", &|_| None)
            .is_err()
    );
}

#[test]
fn cli_config_check_effective_and_injection_e2e() {
    let dir = temp_dir("cli-e2e");
    let (data_dir, pw_file, cfg_path) = (
        dir.as_path().join("spawn-data-uncreated"),
        dir.as_path().join("db.secret"),
        dir.as_path().join("spawn.toml"),
    );
    let (db_sec, tok_sec) = ("UltraSecretDbPass_98765", "UltraSecretServeToken_54321");
    fs::write(&pw_file, format!("{db_sec}\r\n")).unwrap();
    fs::set_permissions(&pw_file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&cfg_path, format!(
        "schema_version = 1\n[instance]\nname = \"e2e\"\ndata_dir = \"{}\"\n\
         [database]\nhost = \"127.0.0.1\"\nport = 1\nname = \"spawn_e2e\"\nuser = \"spawn\"\npassword = {{ from_file = \"{}\" }}\n\
         [server]\nlisten = \"127.0.0.1:8888\"\nauth = \"token\"\ntoken = {{ from_env = \"E2E_SERVE_TOKEN\" }}\n",
        data_dir.display(), pw_file.display()
    )).unwrap();
    let cfg_s = cfg_path.to_str().unwrap();

    let chk = spawn_bin(
        &["--config", cfg_s, "config", "check", "--json"],
        &[("E2E_SERVE_TOKEN", tok_sec)],
    );
    assert_eq!(chk.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&chk.stdout).unwrap()["ok"],
        json!(true)
    );
    assert!(!data_dir.exists(), "config check must stay read-only");

    let eff = spawn_bin(
        &["--config", cfg_s, "config", "effective", "--json"],
        &[("E2E_SERVE_TOKEN", tok_sec)],
    );
    let eff_out = String::from_utf8_lossy(&eff.stdout);
    assert_eq!(eff.status.code(), Some(0));
    assert!(!eff_out.contains(db_sec) && !eff_out.contains(tok_sec));
    assert_eq!(
        serde_json::from_str::<Value>(&eff_out).unwrap()["env"]["SPAWN_SERVE_TOKEN"],
        json!("***")
    );

    let fleet = spawn_bin(
        &["--config", cfg_s, "fleet"],
        &[("E2E_SERVE_TOKEN", tok_sec)],
    );
    assert_eq!(fleet.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&fleet.stderr).contains("SPAWN_DATABASE_URL is not set"));
    let tmux_cfg = dir.as_path().join("tmux.toml");
    fs::write(
        &tmux_cfg,
        "schema_version = 1\n[instance]\ndata_dir = \"/srv/s\"\n[terminal]\nbackend = \"tmux\"\n",
    )
    .unwrap();
    let tmux_out = spawn_bin(
        &["config", "check", "--config", tmux_cfg.to_str().unwrap()],
        &[],
    );
    assert!(
        !tmux_out.status.success() && String::from_utf8_lossy(&tmux_out.stderr).contains("tmux")
    );
}

#[test]
fn cli_config_init_from_host_and_docker_plan_e2e() {
    let dir = temp_dir("cli-init-plan");
    let fake_home = dir.as_path().join("home");
    fs::create_dir_all(fake_home.join(".ssh")).unwrap();
    fs::write(fake_home.join(".gitconfig"), "[user]\n\tname = Ada\n").unwrap();
    fs::write(fake_home.join(".ssh/id_ed25519"), "SECRET_SSH_KEY").unwrap();
    let gen_toml = dir.as_path().join("from-host.toml");
    let init_data = dir.as_path().join("init-data");
    let init = spawn_bin(
        &[
            "config",
            "init",
            "--from-host",
            "--data-dir",
            init_data.to_str().unwrap(),
            "--output",
            gen_toml.to_str().unwrap(),
        ],
        &[("HOME", fake_home.to_str().unwrap())],
    );
    assert_eq!(init.status.code(), Some(0));
    assert!(
        fs::read_to_string(&gen_toml)
            .unwrap()
            .contains("workspace_backend = \"d6\"")
    );
    let plan = spawn_bin(
        &[
            "config",
            "docker-plan",
            "--config",
            gen_toml.to_str().unwrap(),
            "--json",
        ],
        &[("HOME", fake_home.to_str().unwrap())],
    );
    let pj: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(
        (
            plan.status.code(),
            &pj["ok"],
            &pj["env"]["SPAWN_ENGINE_VIEW"]
        ),
        (Some(0), &json!(true), &json!("container"))
    );
    let ro = pj["readonly_mounts"].as_array().unwrap();
    assert!(
        ro.iter()
            .any(|m| m["container"] == "/home/spawn/.gitconfig")
    );
    assert!(
        !ro.iter()
            .any(|m| m["container"].as_str().is_some_and(|s| s.contains(".ssh")))
    );
}

fn verify_unreachable_endpoint_redaction(root_s: &str) {
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let cport = closed.local_addr().unwrap().port();
    drop(closed);
    let sr =
        format!("http://relayuser:RelaySecretPass99@127.0.0.1:{cport}/v1?api_key=RelayQueryTok88");
    let sj =
        format!("http://judgeuser:JudgeSecretPass77@127.0.0.1:{cport}/v1?token=JudgeQueryTok66");
    let json_out = spawn_bin(
        &["doctor", "--json", "--root", root_s],
        &[("SPAWN_MODEL_RELAY", &sr), ("SPAWN_JUDGE_URL", &sj)],
    );
    let human_out = spawn_bin(
        &["doctor", "--root", root_s],
        &[("SPAWN_MODEL_RELAY", &sr), ("SPAWN_JUDGE_URL", &sj)],
    );
    let dj: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(
        (
            &dj["model_endpoints"]["model_relay"]["status"],
            &dj["model_endpoints"]["judge"]["status"]
        ),
        (&json!("unreachable"), &json!("unreachable"))
    );
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&json_out.stdout),
        String::from_utf8_lossy(&human_out.stdout)
    );
    for secret in [
        "RelaySecretPass99",
        "RelayQueryTok88",
        "JudgeSecretPass77",
        "JudgeQueryTok66",
    ] {
        assert!(!all.contains(secret), "leaked {secret}");
    }
}

#[test]
fn cli_doctor_origins_and_model_endpoint_probing_matrix() {
    let dir = temp_dir("doctor");
    let root_s = dir.as_path().to_str().unwrap();
    let cfg_path = dir.as_path().join("spawn.toml");
    fs::write(
        &cfg_path,
        format!("schema_version = 1\n[instance]\ndata_dir = \"{root_s}\"\n"),
    )
    .unwrap();

    let d_flag: Value = serde_json::from_slice(
        &spawn_bin(
            &["doctor", "--config", cfg_path.to_str().unwrap(), "--json"],
            &[],
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(
        (
            &d_flag["config_path_origin"],
            &d_flag["probe_root_origin"],
            &d_flag["model_endpoints"]["model_relay"]["status"],
            &d_flag["model_endpoints"]["judge"]["status"]
        ),
        (
            &json!("flag"),
            &json!("file"),
            &json!("not_configured"),
            &json!("not_configured")
        )
    );
    let d_env: Value = serde_json::from_slice(
        &spawn_bin(
            &["doctor", "--json"],
            &[("SPAWN_CONFIG", cfg_path.to_str().unwrap())],
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(d_env["config_path_origin"], json!("env"));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ok_port = listener.local_addr().unwrap().port();
    let srv = thread::spawn(move || {
        for _ in 0..2 {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
            );
        }
    });
    let ep = format!("http://127.0.0.1:{ok_port}");
    let ok_out = spawn_bin(
        &["doctor", "--json", "--root", root_s],
        &[
            ("SPAWN_MODEL_RELAY", &ep),
            ("SPAWN_JUDGE_URL", &ep),
            ("SPAWN_DEFAULT_MODEL", "claude-opus-5-5"),
        ],
    );
    srv.join().unwrap();
    let ok_j: Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert_eq!(
        (
            &ok_j["model_endpoints"]["model_relay"]["status"],
            &ok_j["model_endpoints"]["judge"]["http_status"],
            &ok_j["model_endpoints"]["model_slots"]["default"]
        ),
        (&json!("ok"), &json!(200), &json!("claude-opus-5-5"))
    );
    verify_unreachable_endpoint_redaction(root_s);
}
