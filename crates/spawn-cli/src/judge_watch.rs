//! Watches model-judge calls and records one `host.judge` control record per
//! answering/failing crossing (two consecutive failures within [`IN_A_ROW_MS`] -> `down`;
//! first answer after `down` -> `up`).

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use spawn_core::observe::{JudgeError, JudgeInput, Judgement, RETRY_MAX, StateJudge};
use spawn_postgres::PostgresStore;

const ERROR_CHARS: usize = 300;
const IN_A_ROW_MS: i64 = 15 * 60 * 1000;
const _: () = assert!(RETRY_MAX.as_millis() < IN_A_ROW_MS as u128);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Up,
    Failing { at_ms: i64 },
    Down { failed: u64 },
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn brief(error: &str) -> String {
    let mut text = crate::alerts::scrub(error);
    if let Some(at) = text.find("HTTP ") {
        let digits = text[at + 5..]
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len() - at - 5);
        let end = at + 5 + digits;
        if digits > 0 && end < text.len() {
            text = format!("{} (answer body left out)", &text[..end]);
        }
    }
    for marker in ["key=", "token=", "Bearer "] {
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find(marker) {
            let start = at + marker.len();
            out.push_str(&rest[..start]);
            let val = &rest[start..];
            let end = val
                .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ')'))
                .unwrap_or(val.len());
            if end > 0 {
                out.push_str("***");
            }
            rest = &val[end..];
        }
        out.push_str(rest);
        text = out;
    }
    text.chars().take(ERROR_CHARS).collect()
}

pub(crate) struct WatchedJudge {
    inner: Arc<dyn StateJudge>,
    store: Arc<PostgresStore>,
    standing: Mutex<Standing>,
    said: Mutex<Option<String>>,
}

impl WatchedJudge {
    pub(crate) fn new(inner: Arc<dyn StateJudge>, store: Arc<PostgresStore>) -> Self {
        let standing = match store.host_judge() {
            Ok(records) => standing_of(&records, inner.name()),
            Err(error) => {
                eprintln!(
                    "judge watch: cannot read the judge's last record ({error}); \
                     a failure records `down` again"
                );
                Standing::Up
            }
        };
        Self {
            inner,
            store,
            standing: Mutex::new(standing),
            said: Mutex::new(None),
        }
    }

    fn record(&self, record: &Value) -> bool {
        match self.store.host_record(record) {
            Ok(_) => {
                *self
                    .said
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                true
            }
            Err(error) => {
                let msg = error.to_string();
                let mut said = self
                    .said
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if said.as_deref() != Some(msg.as_str()) {
                    eprintln!("judge watch: cannot record {}: {msg}", record["state"]);
                    *said = Some(msg);
                }
                false
            }
        }
    }
}

fn standing_of(records: &Value, judge: &str) -> Standing {
    let latest = records
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["judge"] == judge);
    match latest.and_then(|r| r["state"].as_str()) {
        Some("down") => Standing::Down { failed: 0 },
        _ => Standing::Up,
    }
}

impl WatchedJudge {
    fn observe_result(
        &self,
        result: Result<Judgement, JudgeError>,
    ) -> Result<Judgement, JudgeError> {
        let mut standing = self
            .standing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (&result, *standing) {
            (Err(_), Standing::Up) => *standing = Standing::Failing { at_ms: now_ms() },
            (Err(_), Standing::Failing { at_ms })
                if now_ms().saturating_sub(at_ms) > IN_A_ROW_MS =>
            {
                *standing = Standing::Failing { at_ms: now_ms() };
            }
            (Err(error), Standing::Failing { at_ms }) => {
                let record = json!({
                    "type": "host.judge", "judge": self.inner.name(), "state": "down",
                    "error": brief(&error.to_string()), "first_failed_ms": at_ms,
                });
                if self.record(&record) {
                    *standing = Standing::Down { failed: 2 };
                }
            }
            (Ok(_), Standing::Failing { .. }) => *standing = Standing::Up,
            (Err(_), Standing::Down { failed }) => {
                *standing = Standing::Down {
                    failed: failed.saturating_add(1),
                };
            }
            (Ok(_), Standing::Down { failed }) => {
                let record = json!({
                    "type": "host.judge", "judge": self.inner.name(), "state": "up",
                    "failed_calls": failed,
                });
                if self.record(&record) {
                    *standing = Standing::Up;
                }
            }
            (Ok(_), Standing::Up) => {}
        }
        result
    }
}

impl StateJudge for WatchedJudge {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn judge(&self, input: &JudgeInput) -> Result<Judgement, JudgeError> {
        self.observe_result(self.inner.judge(input))
    }

    fn judge_within(
        &self,
        input: &JudgeInput,
        timeout: std::time::Duration,
    ) -> Result<Judgement, JudgeError> {
        self.observe_result(self.inner.judge_within(input, timeout))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{IN_A_ROW_MS, Standing, WatchedJudge, brief, now_ms, standing_of};
    use serde_json::{Value, json};
    use spawn_core::observation::{Confidence, SemanticState};
    use spawn_core::observe::{JudgeError, JudgeInput, Judgement, StateJudge};
    use spawn_postgres::PostgresStore;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Switch(AtomicBool);
    impl StateJudge for Switch {
        fn name(&self) -> &'static str {
            "jev"
        }
        fn judge(&self, _: &JudgeInput) -> Result<Judgement, JudgeError> {
            if self.0.load(Ordering::SeqCst) {
                Err(JudgeError::Unavailable(
                    "502 from http://relay:pa55w0rd@host.orb.internal:8118/v1".into(),
                ))
            } else {
                Ok(Judgement::of(
                    SemanticState::Working,
                    Confidence::new(0.9).unwrap(),
                ))
            }
        }
    }

    fn records(store: &PostgresStore) -> Vec<Value> {
        store
            .backup_records("host.judge", 0, 100)
            .unwrap()
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|e| e["record"].clone())
            .collect()
    }

    #[test]
    fn judge_crossings_restart_gap_and_scrubbing_contract() {
        assert_eq!(
            brief("judge unavailable: HTTP 502: {\"echo\": \"Bearer abc\"}"),
            "judge unavailable: HTTP 502 (answer body left out)"
        );
        assert_eq!(
            brief("connect http://u:pw@relay:8118/v1?key=s3cr3t&x=1 failed, token=t0k Bearer b3"),
            "connect http://u:***@relay:8118/v1?key=***&x=1 failed, token=*** Bearer ***"
        );
        assert_eq!(
            brief("judge unavailable: HTTP 502"),
            "judge unavailable: HTTP 502"
        );
        assert_eq!(brief(&"x".repeat(400)).len(), 300);

        let schema = spawn_postgres::testing::TestSchema::new("judge_watch");
        let store = Arc::new(schema.store());
        let sw = Arc::new(Switch(AtomicBool::new(false)));
        let watched = WatchedJudge::new(sw.clone(), store.clone());
        let input = JudgeInput::default();
        assert!(watched.judge(&input).is_ok());
        sw.0.store(true, Ordering::SeqCst);
        assert!(watched.judge(&input).is_err());
        sw.0.store(false, Ordering::SeqCst);
        assert!(watched.judge(&input).is_ok() && records(&store).is_empty());

        sw.0.store(true, Ordering::SeqCst);
        let before = now_ms();
        for _ in 0..5 {
            assert!(watched.judge(&input).is_err());
        }
        let down = records(&store);
        assert_eq!(
            (down.len(), &down[0]["state"], &down[0]["judge"]),
            (1, &json!("down"), &json!("jev"))
        );
        let first = down[0]["first_failed_ms"].as_i64().unwrap();
        assert!(first >= before && first <= now_ms());
        let err = down[0]["error"].as_str().unwrap_or_default();
        assert!(err.contains("502") && !err.contains("pa55w0rd"));

        let restarted = WatchedJudge::new(sw.clone(), store.clone());
        assert!(restarted.judge(&input).is_err() && records(&store).len() == 1);
        sw.0.store(false, Ordering::SeqCst);
        assert!(restarted.judge(&input).is_ok() && restarted.judge(&input).is_ok());
        let all = records(&store);
        assert_eq!(
            (all.len(), &all[1]["state"], &all[1]["failed_calls"]),
            (2, &json!("up"), &json!(1))
        );
        assert_eq!(
            standing_of(&store.host_judge().unwrap(), "jev"),
            Standing::Up
        );

        // Gap beyond IN_A_ROW_MS starts a fresh failure window; store rejects malformed records.
        let s2 = spawn_postgres::testing::TestSchema::new("judge_gap_shape");
        let st2 = Arc::new(s2.store());
        let w2 = WatchedJudge::new(Arc::new(Switch(AtomicBool::new(true))), st2.clone());
        *w2.standing.lock().unwrap() = Standing::Failing {
            at_ms: now_ms() - IN_A_ROW_MS - 1,
        };
        let b2 = now_ms();
        assert!(w2.judge(&input).is_err() && records(&st2).is_empty());
        assert!(w2.judge(&input).is_err());
        let d2 = records(&st2);
        assert!(d2.len() == 1 && d2[0]["first_failed_ms"].as_i64().unwrap() >= b2);

        for bad in [
            json!({"type": "host.judge", "state": "down", "error": "x"}),
            json!({"type": "host.judge", "judge": "jev", "state": "sideways"}),
            json!({"type": "host.judge", "judge": "jev", "state": "down"}),
            json!({"type": "host.judge", "judge": "jev", "state": "down", "error": "x"}),
            json!({"type": "host.judge", "judge": "jev", "state": "up"}),
        ] {
            assert!(st2.host_record(&bad).is_err(), "{bad}");
        }
        assert!(st2.host_record(&json!({"type": "host.judge", "judge": "jev", "state": "down", "error": "timeout", "first_failed_ms": 1})).is_ok());
    }
}
