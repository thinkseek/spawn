//! Periodic background sampling of `host.core_lines` figures (objective 090).

use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use spawn_postgres::PostgresStore;

pub(crate) const SAMPLE_EVERY_SECS: u64 = 3600;
const RETRY_MS: i64 = 60_000;
pub(crate) const READ_LIMIT_MS: i64 = 300_000;

pub(crate) struct Reading<V = Map<String, Value>> {
    answer: Receiver<Result<V, String>>,
    worker: Option<JoinHandle<()>>,
    computed: Arc<OnceLock<Duration>>,
}

impl<V: Send + 'static> Reading<V> {
    pub(crate) fn spawn(read: impl FnOnce() -> Result<V, String> + Send + 'static) -> Self {
        let (send, answer) = std::sync::mpsc::channel();
        let computed = Arc::new(OnceLock::new());
        let took = Arc::clone(&computed);
        let worker = std::thread::Builder::new()
            .name("core-lines-sample".to_string())
            .spawn(move || {
                let begun = Instant::now();
                let values = read();
                let _ = took.set(begun.elapsed());
                let _ = send.send(values);
            })
            .ok();
        if worker.is_none() {
            let (s, a) = std::sync::mpsc::channel();
            let _ = s.send(Err("could not start the reading's thread".to_string()));
            return Self {
                answer: a,
                worker: None,
                computed: Arc::new(OnceLock::from(Duration::ZERO)),
            };
        }
        Self {
            answer,
            worker,
            computed,
        }
    }

    #[cfg(test)]
    pub(crate) fn done(values: Result<V, String>) -> Self {
        let (send, answer) = std::sync::mpsc::channel();
        let _ = send.send(values);
        Self {
            answer,
            worker: None,
            computed: Arc::new(OnceLock::from(Duration::ZERO)),
        }
    }

    pub(crate) fn running(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| !w.is_finished())
    }

    pub(crate) fn try_answer(&self) -> Result<Result<V, String>, TryRecvError> {
        self.answer.try_recv()
    }

    pub(crate) fn computed(&self) -> Option<Duration> {
        self.computed.get().copied()
    }
}

pub(crate) struct Sampler {
    every_ms: i64,
    due_ms: i64,
    reading: Option<(Reading, i64)>,
    abandoned: Option<Reading>,
}

pub(crate) fn every_ms_from_env() -> (i64, Option<String>) {
    let name = "SPAWN_CORE_LINES_SAMPLE_SECS";
    let (secs, warning) = match crate::config::env_value(name) {
        None => (SAMPLE_EVERY_SECS, None),
        Some(text) => match text.trim().parse::<u64>() {
            Ok(secs) if secs > 0 => (secs, None),
            _ => (
                SAMPLE_EVERY_SECS,
                Some(format!(
                    "{name}: {text:?} is not a number of seconds above 0; using {SAMPLE_EVERY_SECS}"
                )),
            ),
        },
    };
    (
        i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX),
        warning,
    )
}

impl Sampler {
    pub(crate) fn from_env() -> (Self, Option<String>) {
        let (every_ms, warning) = every_ms_from_env();
        (Self::every(every_ms), warning)
    }

    pub(crate) fn every(every_ms: i64) -> Self {
        Self {
            every_ms: every_ms.max(1),
            due_ms: i64::MIN,
            reading: None,
            abandoned: None,
        }
    }

    pub(crate) fn due(&self, now_ms: i64) -> bool {
        self.due_ms <= now_ms
    }

    fn failed(&mut self, now_ms: i64, why: &str) -> Result<Option<String>, String> {
        let wait = RETRY_MS.min(self.every_ms);
        self.due_ms = now_ms.saturating_add(wait);
        Err(format!(
            "core lines sample: {why}; trying again in {} s",
            wait / 1000
        ))
    }

    pub(crate) fn check_with(
        &mut self,
        now_ms: i64,
        start: impl FnOnce() -> Reading,
        write: impl FnOnce(&Value) -> Result<i64, String>,
    ) -> Result<Option<String>, String> {
        if self.abandoned.as_ref().is_some_and(|old| !old.running()) {
            self.abandoned = None;
        }
        if self.reading.is_none() {
            if !self.due(now_ms) || self.abandoned.is_some() {
                return Ok(None);
            }
            self.reading = Some((start(), now_ms));
        }
        let Some((reading, started)) = self.reading.take() else {
            return Ok(None);
        };
        let values = match reading.answer.try_recv() {
            Err(TryRecvError::Empty) => {
                if now_ms.saturating_sub(started) < READ_LIMIT_MS {
                    self.reading = Some((reading, started));
                    return Ok(None);
                }
                self.abandoned = Some(reading);
                return self.failed(
                    now_ms,
                    &format!("the reading took over {} s", READ_LIMIT_MS / 1000),
                );
            }
            Err(TryRecvError::Disconnected) => {
                return self.failed(now_ms, "the reading ended without an answer");
            }
            Ok(Err(error)) => return self.failed(now_ms, &error),
            Ok(Ok(values)) => values,
        };
        let count = values.len();
        if let Err(error) = write(&json!({"type": "host.core_lines", "values": values})) {
            return self.failed(now_ms, &error);
        }
        self.due_ms = now_ms.saturating_add(self.every_ms);
        Ok(Some(format!(
            "core lines: sampled {count} figures with a value"
        )))
    }

    pub(crate) fn check(
        &mut self,
        store: &PostgresStore,
        now_ms: i64,
    ) -> Result<Option<String>, String> {
        self.check_with(
            now_ms,
            || Reading::spawn(crate::serve::core_lines::sample_values),
            |sample| store.host_record(sample).map_err(|e| e.to_string()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{READ_LIMIT_MS, Reading, Sampler};
    use serde_json::{Map, Value, json};

    const H: i64 = 3_600_000;

    fn values() -> Map<String, Value> {
        Map::from_iter([("storage.free_bytes".to_string(), json!(120))])
    }

    #[test]
    fn sampler_cadence_retries_and_nonblocking_abandonment_contract() {
        let mut s = Sampler::every(H);
        let mut written = Vec::new();
        let at = |s: &mut Sampler, now: i64, w: &mut Vec<(i64, Value)>, fail: bool| {
            s.check_with(
                now,
                || Reading::done(Ok(values())),
                |v| {
                    if fail {
                        return Err("down".into());
                    }
                    w.push((now, v.clone()));
                    Ok(1)
                },
            )
            .map(|l| l.is_some())
        };
        let t0 = 1_000_000;
        assert_eq!(at(&mut s, t0, &mut written, false), Ok(true));
        assert_eq!(at(&mut s, t0 + 1, &mut written, false), Ok(false));
        assert_eq!(at(&mut s, t0 + H - 1, &mut written, false), Ok(false));
        assert!(
            at(&mut s, t0 + H, &mut written, true)
                .unwrap_err()
                .contains("down")
        );
        assert_eq!(at(&mut s, t0 + H + 59_999, &mut written, false), Ok(false));
        assert_eq!(at(&mut s, t0 + H + 60_000, &mut written, false), Ok(true));
        assert_eq!(at(&mut s, t0 + 2 * H, &mut written, false), Ok(false));
        assert_eq!(
            at(&mut s, t0 + 2 * H + 60_000, &mut written, false),
            Ok(true)
        );
        assert_eq!(
            written.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            [t0, t0 + H + 60_000, t0 + 2 * H + 60_000]
        );
        assert_eq!(
            written[0].1,
            json!({"type": "host.core_lines", "values": {"storage.free_bytes": 120}})
        );

        let mut f = Sampler::every(H);
        assert!(
            f.check_with(0, || Reading::done(Err("no store".into())), |_| Ok(1))
                .unwrap_err()
                .contains("no store")
        );
        assert!(!f.due(59_999) && f.due(60_000));

        let (release, hold) = std::sync::mpsc::channel::<()>();
        let (mut slow, mut started, mut wcount) = (Sampler::every(H), 0, 0);
        let mut check = |s: &mut Sampler, now: i64, h: Option<std::sync::mpsc::Receiver<()>>| {
            let begun = std::time::Instant::now();
            let res = s.check_with(
                now,
                || {
                    started += 1;
                    Reading::spawn(move || {
                        if let Some(h) = h {
                            let _ = h.recv();
                        }
                        Ok(values())
                    })
                },
                |_| {
                    wcount += 1;
                    Ok(1)
                },
            );
            assert!(begun.elapsed() < std::time::Duration::from_secs(2));
            res
        };
        assert_eq!(check(&mut slow, 0, Some(hold)), Ok(None));
        assert_eq!(check(&mut slow, 1000, None), Ok(None));
        assert!(
            check(&mut slow, READ_LIMIT_MS, None)
                .unwrap_err()
                .contains("took over")
        );
        assert_eq!(check(&mut slow, READ_LIMIT_MS + 60_000, None), Ok(None));
        release.send(()).unwrap();
        let (mut now, mut line) = (READ_LIMIT_MS + 61_000, Ok(None));
        for _ in 0..200 {
            line = check(&mut slow, now, None);
            if line != Ok(None) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            now += 10;
        }
        assert!(line.is_ok_and(|l| l.is_some()) && started == 2 && wcount == 1);
    }
}
