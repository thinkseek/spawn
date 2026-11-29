#![cfg(test)]

use super::{GateFailure, PrivateDirectory, run_bounded};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

fn shell(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.arg("-c").arg(script);
    command
}

fn bounded(script: &str, limit: Duration) -> Result<super::Run, GateFailure> {
    let directory = PrivateDirectory::create().expect("directory");
    run_bounded(shell(script), limit, directory.path())
}

#[test]
fn a_command_past_its_deadline_is_killed() {
    let started = Instant::now();
    let killed = bounded("exec sleep 30", Duration::from_millis(300));
    assert!(matches!(killed, Err(GateFailure::Timeout)));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_command_inside_its_deadline_returns_its_output() {
    let run = bounded(
        "echo accepted; echo forged >&2; exit 3",
        Duration::from_secs(10),
    )
    .expect("output");
    assert!(run.stdout.contains("accepted"));
    assert!(!run.stdout.contains("forged"), "stderr stays out of stdout");
    assert!(run.stderr.contains("forged"));
    assert_eq!(run.status.code(), Some(3));
}

#[test]
fn a_timeout_kills_the_whole_group() {
    let marker = std::env::temp_dir().join(format!("spawn-group-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let script = format!("(sleep 2; touch {}) & sleep 30", marker.display());
    let killed = bounded(&script, Duration::from_millis(300));
    assert!(matches!(killed, Err(GateFailure::Timeout)));
    std::thread::sleep(Duration::from_secs(3));
    assert!(!marker.exists(), "the background child died with the gate");
}

/// A halt (a drain past its bound, [`super::Halt`]) kills the running
/// gate's whole group before it returns, and the thread that ran it
/// never returns from it (so nothing is recorded for it); a thread
/// halted before its gate starts starts none.
#[test]
fn a_halt_kills_the_whole_group_and_returns_nothing() {
    let dir = std::env::temp_dir().join(format!("spawn-halt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let (running, marker, returned) = (
        dir.join("running"),
        dir.join("marker"),
        dir.join("returned"),
    );
    let halt = std::sync::Arc::new(super::Halt::default());
    let thread_halt = std::sync::Arc::clone(&halt);
    let script = format!(
        "(sleep 2; touch {}) & echo $$ >{}; sleep 60",
        marker.display(),
        running.display()
    );
    let returned_mark = returned.clone();
    // Never joined: a halted gate's thread parks for good.
    let _gate = std::thread::spawn(move || {
        super::halt_with(thread_halt);
        let _ = bounded(&script, Duration::from_mins(5));
        std::fs::write(returned_mark, "").expect("mark");
    });
    let deadline = Instant::now() + Duration::from_mins(5);
    while std::fs::read_to_string(&running).map_or(true, |text| text.trim().is_empty())
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let group: u32 = std::fs::read_to_string(&running)
        .expect("the gate started")
        .trim()
        .parse()
        .expect("its pid");
    halt.halt();
    let deadline = Instant::now() + Duration::from_secs(10);
    let gone = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
            stat.rfind(')')
                .and_then(|end| stat[end + 1..].split_whitespace().next())
                .is_none_or(|state| state == "Z" || state == "X")
        })
    };
    while !gone(group) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(gone(group), "the gate's leader is gone");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!marker.exists(), "the background child died with the gate");
    assert!(!returned.exists(), "a halted gate returns nothing");

    // Halted before it starts: no gate runs, and nothing returns.
    let after = dir.join("after");
    let after_returned = dir.join("after-returned");
    let (script, mark) = (format!("touch {}", after.display()), after_returned.clone());
    let early = std::sync::Arc::new(super::Halt::default());
    early.halt();
    let _late = std::thread::spawn(move || {
        super::halt_with(early);
        let _ = bounded(&script, Duration::from_mins(5));
        std::fs::write(mark, "").expect("mark");
    });
    std::thread::sleep(Duration::from_secs(1));
    assert!(!after.exists(), "no gate starts on a halted thread");
    assert!(!after_returned.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A halted gate's thread, which parks for good and never drops its
/// gate's private directory, removes that directory before it parks:
/// both when the halt kills a running gate and when it came before the
/// gate started.
#[test]
fn a_halted_gate_removes_its_private_directory() {
    let wait_gone = |path: &Path| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        !path.exists()
    };
    // Halted while its gate runs.
    let running = std::sync::Arc::new(super::Halt::default());
    let thread_halt = std::sync::Arc::clone(&running);
    let (tell, told) = std::sync::mpsc::channel();
    // Never joined: a halted gate's thread parks for good.
    let _gate = std::thread::spawn(move || {
        super::halt_with(thread_halt);
        let directory = PrivateDirectory::create().expect("directory");
        let started = directory.path().join("started");
        tell.send(directory.path().to_path_buf()).expect("tell");
        let _ = run_bounded(
            shell(&format!("touch {}; exec sleep 60", started.display())),
            Duration::from_mins(5),
            directory.path(),
        );
    });
    let path = told.recv().expect("the gate's directory");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.join("started").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(path.join("started").exists(), "the gate started");
    running.halt();
    assert!(wait_gone(&path), "removed: {}", path.display());

    // Halted before its gate starts.
    let early = std::sync::Arc::new(super::Halt::default());
    early.halt();
    let (tell, told) = std::sync::mpsc::channel();
    let _late = std::thread::spawn(move || {
        super::halt_with(early);
        let directory = PrivateDirectory::create().expect("directory");
        tell.send(directory.path().to_path_buf()).expect("tell");
        let _ = run_bounded(shell("true"), Duration::from_mins(5), directory.path());
    });
    let path = told.recv().expect("the gate's directory");
    assert!(wait_gone(&path), "removed: {}", path.display());
}

/// A stop on the gate's thread (an owner's urgent landing,
/// [`super::stop_with`]) kills the whole group, as a timeout does, and
/// is an abort with [`super::STOPPED`]; a gate that thread would start
/// after it does not start.
#[test]
fn a_stop_kills_the_whole_group_and_starts_no_gate_after() {
    let dir = std::env::temp_dir().join(format!("spawn-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let (running, marker, after) = (dir.join("running"), dir.join("marker"), dir.join("after"));
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_flag = std::sync::Arc::clone(&flag);
    let script = format!(
        "(sleep 2; touch {}) & touch {}; sleep 60",
        marker.display(),
        running.display()
    );
    let second = format!("touch {}", after.display());
    let gate = std::thread::spawn(move || {
        super::stop_with(thread_flag);
        let first = bounded(&script, Duration::from_mins(5));
        let second = bounded(&second, Duration::from_mins(5));
        (first, second)
    });
    let deadline = Instant::now() + Duration::from_mins(5);
    while !running.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(running.exists(), "the gate started");
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let (first, second) = gate.join().expect("the gate's thread");
    assert!(
        matches!(&first, Err(GateFailure::Aborted { reason, .. }) if reason == super::STOPPED),
        "{first:?}"
    );
    assert!(matches!(second, Err(GateFailure::Aborted { .. })));
    assert!(!after.exists(), "no gate starts on a stopped thread");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!marker.exists(), "the background child died with the gate");
    let _ = std::fs::remove_dir_all(&dir);
}
