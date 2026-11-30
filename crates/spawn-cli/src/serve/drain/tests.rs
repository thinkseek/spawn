use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use spawn_host::systemd::Notify;

use super::{Drain, Signal, Signals};
use crate::serve::reload::{Reloader, StreamLimits};
use crate::serve::stream::Hub;
use crate::serve::transport::BoundServer;

#[test]
fn a_stop_wins_over_a_reload_and_two_reloads_are_one() {
    let signals = Signals::unregistered();
    signals.raise(Signal::Reload);
    signals.raise(Signal::Reload);
    assert!(signals.next_reload());
    signals.raise(Signal::Reload);
    signals.raise(Signal::Stop);
    assert!(!signals.next_reload(), "a stop wins over a reload");
    assert!(!signals.next_reload(), "a stop stays set");
    signals.wait_stop();
}

/// A reload held reading its file (a FIFO nobody writes) does not hold
/// the stop: the drain begins at once.
#[test]
fn a_stop_is_answered_while_a_reload_is_held_reading_its_file() {
    let dir = crate::storage::tests::scratch("serve-drain-held-reload");
    let fifo = dir.join("spawn.env");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .expect("a FIFO");
    let limits = StreamLimits {
        slots: 4,
        per_peer: 4,
    };
    let reloader = Reloader::new(Some(fifo.clone()), &|_: &str| None, limits, None);
    let signals = Signals::unregistered();
    let (stopped, told) = mpsc::channel();
    super::watch(
        "test",
        signals.clone(),
        reloader,
        Notify::off(),
        move || {
            stopped.send(()).ok();
        },
    )
    .expect("the threads");
    signals.raise(Signal::Reload);
    // The reload thread takes it within its look and waits on the FIFO.
    std::thread::sleep(Duration::from_millis(400));
    signals.raise(Signal::Stop);
    assert_eq!(
        told.recv_timeout(Duration::from_secs(5)),
        Ok(()),
        "the drain begins while the reload still waits"
    );
    // A writer that opens and closes ends the reload's read (opened
    // without waiting: with no reader it fails instead).
    drop(rustix::fs::open(
        &fifo,
        rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    ));
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_drain_asked_before_a_door_is_listened_on_drains_that_door_too() {
    let drain = Drain::new();
    let hub = Hub::new(4);
    let live = hub.subscribe();
    drain.begin(Some(&hub));
    assert!(drain.asked());
    assert!(live.restarting(), "the streams are told to come back");
    assert!(
        hub.subscribe().restarting(),
        "a stream that comes later is ended at once"
    );
    // A door listened on after the drain (a listener stopped and listened
    // on again) is drained as it is watched: its `recv` ends.
    let door = BoundServer::bind("127.0.0.1:0").expect("listen");
    drain.watch(door.drainer());
    let (ended, waited) = mpsc::channel();
    let door = Arc::new(door);
    let receiving = Arc::clone(&door);
    std::thread::spawn(move || {
        ended.send(receiving.recv().is_err()).ok();
    });
    assert_eq!(
        waited.recv_timeout(Duration::from_secs(10)),
        Ok(true),
        "a drained door takes no more requests"
    );
}

/// A door is opened under the drain only while it is not asked: once it
/// is, `open` runs nothing and says so, and a wait for the drain ends at
/// once (one under way is woken as the drain is asked).
#[test]
fn no_door_is_opened_once_the_drain_is_asked_and_a_wait_for_it_wakes() {
    let drain = Arc::new(Drain::new());
    assert!(!drain.wait_asked(Duration::from_millis(10)), "not asked");
    let door = drain
        .open(|| BoundServer::bind("127.0.0.1:0"))
        .expect("bound")
        .expect("opened before the drain");
    let asking = Arc::clone(&drain);
    let asker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        asking.begin(None);
    });
    let began = std::time::Instant::now();
    assert!(
        drain.wait_asked(Duration::from_secs(30)),
        "woken by the drain"
    );
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    asker.join().expect("no panic");
    let (ended, waited) = mpsc::channel();
    std::thread::spawn(move || {
        ended.send(door.recv().is_err()).ok();
    });
    assert_eq!(
        waited.recv_timeout(Duration::from_secs(10)),
        Ok(true),
        "the door opened before the drain is drained"
    );
    let mut opened = false;
    let next = drain
        .open(|| {
            opened = true;
            BoundServer::bind("127.0.0.1:0")
        })
        .expect("nothing failed");
    assert!(next.is_none() && !opened, "nothing opened after the drain");
    assert!(drain.wait_asked(Duration::ZERO));
}
