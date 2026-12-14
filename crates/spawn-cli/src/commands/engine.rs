//! `run`, the command an engine's terminal starts.

use std::process::Command;

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

use crate::config::env_value;

/// The usage of `spawn run`, the only copy (main's help reads it).
pub(crate) const USAGE: &str = "usage: spawn run -- <program> [<argument>...]\n      \
                                (starts the engine inside its terminal, writes its exit status to\n       \
                                SPAWN_EXIT_FILE and forwards its exit code; Spawn configures this,\n       \
                                you do not call it)";

pub(crate) fn run(rest: &[String]) -> Result<i32, String> {
    run_to(rest, env_value("SPAWN_EXIT_FILE").as_deref())
}

fn write_atomic(path: &str, body: &str) {
    let partial = format!("{path}.partial");
    if std::fs::write(&partial, body).is_ok() {
        let _ = std::fs::rename(&partial, path);
    }
}

fn run_to(rest: &[String], exit_file: Option<&str>) -> Result<i32, String> {
    let words = match rest.split_first() {
        Some((first, tail)) if first == "--" => tail,
        Some(_) => rest,
        None => return Err("run needs a program after --".to_string()),
    };
    let (program, arguments) = words
        .split_first()
        .ok_or_else(|| "run needs a program after --".to_string())?;
    let status = Command::new(program)
        .args(arguments)
        .spawn()
        .map_err(|e| format!("start {program}: {e}"))?
        .wait()
        .map_err(|e| e.to_string())?;
    let code = status.code();
    if let Some(path) = exit_file {
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let text = code.map_or_else(String::new, |c| c.to_string());
        write_atomic(path, &text);
        let signal_path = format!("{path}.signal");
        match status.signal() {
            Some(sig) => write_atomic(&signal_path, &sig.to_string()),
            None => {
                let _ = std::fs::remove_file(&signal_path);
            }
        }
    }
    Ok(code.unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::run_to;

    fn words(script: &str) -> Vec<String> {
        vec![
            "--".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            script.to_string(),
        ]
    }

    #[test]
    fn the_runner_writes_the_signal_of_a_killed_engine_beside_the_status() {
        let dir = std::env::temp_dir().join(format!("spawn-exit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let exit = dir.join("exit-exec_1");
        let exit = exit.display().to_string();
        // A program the OS kills: the status file stays empty, and the
        // signal that killed it is beside it (the Bridge records it).
        let code = run_to(&words("kill -9 $$"), Some(&exit)).expect("run");
        assert_eq!(code, 1, "no exit code: run forwards 1");
        assert_eq!(std::fs::read_to_string(&exit).expect("status"), "");
        assert_eq!(
            std::fs::read_to_string(format!("{exit}.signal")).expect("signal"),
            "9"
        );
        // An exit with a code leaves no signal file, and one left by an
        // earlier run of the same path goes.
        let code = run_to(&words("exit 7"), Some(&exit)).expect("run");
        assert_eq!(code, 7);
        assert_eq!(std::fs::read_to_string(&exit).expect("status"), "7");
        assert!(!std::path::Path::new(&format!("{exit}.signal")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
