//! The gate's environment: the variables it receives ([`GATE_ENV`]), the file
//! the deploy reads them from, and the test database withheld when it is on
//! the owner's cluster.

use super::pg_url::cluster_of;
use std::path::{Path, PathBuf};

/// The integrator's variables the gate receives (scripts/rsi/gate.sh lists
/// what it reads). Everything else, the owner's SPAWN_DATABASE_URL first,
/// stays out.
pub(crate) const GATE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "SPAWN_TEST_DATABASE_URL",
    // The free space the gate wants in TMPDIR before it starts
    // (scripts/disk.sh); read outside the sandbox only. The integrator
    // checks the same floor before it starts the gate ([`Room`]); its
    // memory floor, SPAWN_GATE_MIN_FREE_MEMORY_MB, is its own and stays out.
    "SPAWN_GATE_MIN_FREE_GB",
    // How many scenarios the gate runs at once, and the test server's
    // programs it runs a server of its own from (GitHub issue #6): a docker
    // image, or the host's directory of them; all read outside the sandbox
    // only. A gate that gets no test database
    // ([`crate::integrate::NO_TEST_DATABASE`]) gets no server either.
    "SPAWN_GATE_JOBS",
    // The host's scenario budget, every gate together (scripts/rsi/gate.sh,
    // "Host scenario slots"): without it each gate's SPAWN_GATE_JOBS was
    // the whole host's, and two gates doubled the scenario load.
    "SPAWN_GATE_HOST_JOBS",
    // The gate's build share (CARGO_BUILD_JOBS for its build hook and test
    // listing, scripts/rsi/gate.sh): the owner's, when set; unset, a gate
    // builds with cargo's default and a warm at 1. Who claims a slot first
    // (SPAWN_GATE_SLOT_PRIORITY) is not passed: the integrator's gates are
    // normal and its warms are `--base-only`, which is low by itself.
    "SPAWN_GATE_BUILD_JOBS",
    "SPAWN_GATE_PG_IMAGE",
    "SPAWN_GATE_PG_BIN",
    // A tree's deps store (Supply PA's `gate/scenarios/build`, `bind` and
    // `owner-deps.mjs`): a path the owner installs, never the owner's
    // checkout. Without it those scripts use the store's default under
    // $HOME; the gate forwards it into its sandbox (`scripts/rsi/gate.sh`).
    "SUPPLY_PA_DEPS",
];

/// The gate's environment, read through `lookup`: the [`GATE_ENV`]
/// variables that are set. A SPAWN_TEST_DATABASE_URL whose text names the
/// owner's cluster (same host and port, or same socket directory) is
/// withheld here, whatever database it names: the test login is a
/// superuser, and a superuser on the owner's cluster reaches the owner's
/// database. Text is only the cheap first pass; [`withhold_owners_cluster`]
/// decides by the servers' identity. (Not an error: the e2e runs an
/// integrator whose own database is the test database.)
pub(crate) fn gate_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let owner = lookup("SPAWN_DATABASE_URL");
    GATE_ENV
        .iter()
        .filter_map(|name| {
            lookup(name)
                .filter(|value| !value.is_empty())
                .map(|value| ((*name).to_string(), value))
        })
        .filter(|(name, value)| {
            name != "SPAWN_TEST_DATABASE_URL"
                || owner
                    .as_deref()
                    .is_none_or(|owner| cluster_of(owner) != cluster_of(value))
        })
        .collect()
}

/// Where the integrator writes its gate environment for the deploy
/// (`deploy/deploy.sh`, warm_base_cache): set in spawn-integrate's unit to
/// `%h/.config/spawn/gate-env`. Unset, nothing is written.
pub(crate) const GATE_ENV_FILE: &str = "SPAWN_GATE_ENV_FILE";

/// Writes `env` (the integrator's [`gate_env`]) to `path` for the deploy's
/// base-only gate, which must compute the same cache key as the
/// integrator's gates. The deploy read it from `/proc/<pid>/environ`
/// before the integrator was made not dumpable; this file is what it reads
/// now, and it holds the gates' test URL, so: mode 0600 from its creation,
/// under `~/.config/spawn` (denied to engines), written whole (a file
/// beside it, renamed over it).
///
/// The format is `/proc/<pid>/environ`'s, `NAME=value` records each ended
/// by a NUL, with a first record `SPAWN_INTEGRATE_PID=<pid>` so the deploy
/// knows the file is the running integrator's and not a previous one's.
pub(crate) fn write_gate_env(
    path: &Path,
    pid: u32,
    env: &[(String, String)],
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut records = format!("SPAWN_INTEGRATE_PID={pid}\0").into_bytes();
    for (name, value) in env {
        records.extend_from_slice(format!("{name}={value}\0").as_bytes());
    }
    let staged = path.with_file_name(format!(
        ".{}.{pid}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("gate-env")
    ));
    let _ = std::fs::remove_file(&staged);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    let written = file.write_all(&records).and_then(|()| file.sync_all());
    drop(file);
    match written.and_then(|()| std::fs::rename(&staged, path)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&staged);
            Err(error)
        }
    }
}

/// Serializes every read-modify-publish of the `.mode` marker at `path`
/// against every read-check-unlink of [`GateModeGuard::drop`], across
/// threads and processes. Both sides hold an exclusive `flock` on the
/// sibling lock file `.<file_name>.lock` (created mode `0600`) for the
/// whole critical section: the publisher's temp-sibling + rename and the
/// guard's read-prefix + remove. Without this lock an old guard could read
/// the successor's marker mid-publication and unlink the new marker after
/// the rename (R4-1). The lock file itself is never removed, so the inode
/// every contender flocks is stable.
pub(crate) fn with_mode_lock<T>(
    path: &Path,
    f: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock_path = path.with_file_name(format!(
        ".{}.lock",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("gate-mode")
    ));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        // The lock sibling is a stable flock inode; it is never truncated.
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)?;
    let result = f();
    let _ = rustix::fs::flock(&file, rustix::fs::FlockOperation::Unlock);
    result
}

/// Writes `<path>` (the deploy's `<SPAWN_GATE_ENV_FILE>.mode`) for the
/// running persistent integrator: exactly `"<pid> units\n"` when this
/// process runs the loop's unit-backed passes (systemd units available),
/// or `"<pid> children\n"` when it runs the passes as its own children.
/// `deploy/deploy.sh`'s `integrator_uses_units` reads this instead of
/// grepping the installed binary's strings, so a `children` integrator is
/// drained even when the `spawn` binary reports unit support. Like
/// [`write_gate_env`], the file is mode `0600` from creation and written
/// whole via a temp sibling renamed over the target. The publication runs
/// under [`with_mode_lock`] so a concurrent old guard cannot unlink the
/// marker this rename installs.
pub(crate) fn write_gate_mode(path: &Path, pid: u32, units: bool) -> std::io::Result<()> {
    with_mode_lock(path, || write_gate_mode_locked(path, pid, units))
}

fn write_gate_mode_locked(path: &Path, pid: u32, units: bool) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let records = format!("{pid} {}\n", if units { "units" } else { "children" });
    let staged = path.with_file_name(format!(
        ".{}.mode.{pid}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("gate-env")
    ));
    let _ = std::fs::remove_file(&staged);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    let written = file
        .write_all(records.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    match written.and_then(|()| std::fs::rename(&staged, path)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&staged);
            Err(error)
        }
    }
}

/// RAII owner of the persistent integrator's `.mode` marker for one loop run
/// (PR#333 R3 P1-4). The marker is written by [`write_gate_mode`] with this
/// process's pid immediately before the guard is created; when the loop
/// exits (normally, or by unwinding through the integrate entry) the guard
/// removes the marker — but ONLY when its contents still name this process
/// (`format!("{pid} ")` as the prefix). A newer integrator that took the
/// same path and replaced the marker with its own pid is never deleted by
/// the old process's shutdown, so the deploy's mode decision cannot read a
/// missing/stale marker as the old run's.
pub(crate) struct GateModeGuard {
    path: PathBuf,
    pid: u32,
}

impl GateModeGuard {
    pub(crate) fn new(path: PathBuf, pid: u32) -> Self {
        Self { path, pid }
    }
}

impl Drop for GateModeGuard {
    fn drop(&mut self) {
        // The read-prefix-and-unlink runs under the same flock as
        // [`write_gate_mode`]'s publication (R4-1): a successor's rename
        // cannot land between this read and this remove, and a successor
        // that already published is what the prefix check protects.
        let _ = with_mode_lock(&self.path, || -> std::io::Result<()> {
            // Unreadable or already absent: nothing of ours to remove.
            let Ok(contents) = std::fs::read_to_string(&self.path) else {
                return Ok(());
            };
            // The trailing space anchors the pid as a whole token: the marker
            // for pid 123 (`"123 units\n"`) does not start with `"12 "`, so a
            // guard for pid 12 never deletes a newer process's marker.
            if contents.starts_with(&format!("{} ", self.pid)) {
                std::fs::remove_file(&self.path)?;
            }
            Ok(())
        });
    }
}

/// The decisive pass over [`gate_env`]'s result: SPAWN_TEST_DATABASE_URL
/// stays only when the owner's server and the test server both answer with
/// their identity (`identity`, `spawn_postgres::cluster_identity_with_passfile` in the
/// integrator) and the two differ. One server spelled two ways (its socket,
/// a hostname, 127.0.0.2, a LAN address) has one identity. Fails closed: no
/// owner URL, or a connection or query that fails, withholds the test URL
/// too. Returns the environment and, when the URL was withheld, why.
pub(crate) fn withhold_owners_cluster(
    env: &[(String, String)],
    owner: Option<&str>,
    identity: impl Fn(&str) -> Result<String, String>,
) -> (Vec<(String, String)>, Option<String>) {
    let Some((_, test)) = env
        .iter()
        .find(|(name, _)| name == "SPAWN_TEST_DATABASE_URL")
    else {
        return (env.to_vec(), None);
    };
    let reason = match owner {
        None => Some(
            "SPAWN_DATABASE_URL is unset, so the test server cannot be told apart from the owner's"
                .to_string(),
        ),
        Some(owner) => match (identity(owner), identity(test)) {
            (Ok(owner), Ok(test)) if owner != test => None,
            (Ok(_), Ok(_)) => {
                Some("SPAWN_TEST_DATABASE_URL reaches the owner's server".to_string())
            }
            (Err(error), _) => Some(format!(
                "the owner's server has no readable identity: {error}"
            )),
            (_, Err(error)) => Some(format!("the test server has no readable identity: {error}")),
        },
    };
    match reason {
        None => (env.to_vec(), None),
        Some(reason) => (
            env.iter()
                .filter(|(name, _)| name != "SPAWN_TEST_DATABASE_URL")
                .cloned()
                .collect(),
            Some(format!(
                "{reason}; the gate does not get SPAWN_TEST_DATABASE_URL"
            )),
        ),
    }
}

/// The value of `name` in the gate's environment, when set.
pub(super) fn env_value<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread;
    use std::time::Duration;

    const OLD_PID: u32 = 424_242;
    const NEW_PID: u32 = 424_343;

    /// R4-1: the mode lock is an exclusive cross-thread mutex: closures run
    /// by different threads on the same lock file never overlap.
    #[test]
    fn with_mode_lock_serializes_concurrent_closures() {
        let dir = crate::storage::tests::scratch("r4-mode-lock-serial");
        let path = dir.join("gate-env.mode");
        let inside = Arc::new(AtomicBool::new(false));
        let overlaps = Arc::new(AtomicU32::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let path = path.clone();
            let inside = inside.clone();
            let overlaps = overlaps.clone();
            handles.push(thread::spawn(move || {
                for _ in 0..25 {
                    with_mode_lock(&path, || -> std::io::Result<()> {
                        if inside.swap(true, Ordering::AcqRel) {
                            overlaps.fetch_add(1, Ordering::AcqRel);
                        }
                        thread::sleep(Duration::from_millis(2));
                        inside.store(false, Ordering::Release);
                        Ok(())
                    })
                    .expect("the locked closure runs");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("the lock thread finishes");
        }
        assert_eq!(
            overlaps.load(Ordering::Acquire),
            0,
            "two critical sections overlapped despite the flock"
        );
        let lock = dir.join(".gate-env.mode.lock");
        assert!(lock.exists(), "the stable lock sibling is kept");
        let lock_mode = std::fs::metadata(&lock)
            .expect("lock metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            lock_mode, 0o600,
            "the lock file is mode 0600, got {lock_mode:o}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R4-1: the ordered successor scenario — the old guard is alive while
    /// the successor publishes its marker; when the old guard drops it must
    /// leave the successor's exact marker in place.
    #[test]
    fn successor_marker_survives_the_old_guards_locked_drop() {
        let dir = crate::storage::tests::scratch("r4-mode-lock-successor");
        let path = dir.join("gate-env.mode");
        write_gate_mode(&path, OLD_PID, true).expect("the old marker");
        let old_guard = GateModeGuard::new(path.clone(), OLD_PID);
        write_gate_mode(&path, NEW_PID, false).expect("the successor marker");
        drop(old_guard);
        let contents = std::fs::read_to_string(&path).expect("the successor marker remains");
        assert_eq!(contents, format!("{NEW_PID} children\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R4-1: the concurrent race invariant. Across 50 fresh directories an
    /// old guard drops concurrently with a thread repeatedly publishing the
    /// successor marker. Every locked interleaving ends with the successor
    /// marker: the old drop either removes the old marker before any
    /// successor publication (the publisher then installs the new one) or
    /// reads the successor prefix and spares it. The pre-R4 read-then-
    /// unlink window could remove the renamed successor marker.
    #[test]
    fn concurrent_publish_and_old_guard_drop_always_leave_successor() {
        for round in 0..50 {
            let dir = crate::storage::tests::scratch(&format!("r4-mode-lock-race-{round}"));
            let path = dir.join("gate-env.mode");
            write_gate_mode(&path, OLD_PID, true).expect("the old marker");
            let old_guard = GateModeGuard::new(path.clone(), OLD_PID);
            let publisher_path = path.clone();
            let publisher = thread::spawn(move || {
                for _ in 0..32 {
                    write_gate_mode(&publisher_path, NEW_PID, false)
                        .expect("successor publication");
                }
            });
            // Drop the old guard while the publisher is hammering the lock.
            drop(old_guard);
            publisher.join().expect("the publisher finishes");
            let contents = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("round {round}: marker vanished: {error}"));
            assert!(
                contents.starts_with(&format!("{NEW_PID} ")),
                "round {round}: final marker is not the successor: {contents:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
