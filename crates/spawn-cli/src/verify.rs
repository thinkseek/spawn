//! Post-landing objective verification CLI (`spawn verify`) and `/api/verifications` builder.

use serde_json::{Value, json};
pub(crate) use spawn_core::server_error::now_ms;

use crate::Flags;

pub(crate) const LISTED_SINCE_MS: i64 = 1_794_499_200_000;
const A_DAY_MS: i64 = 24 * 3_600_000;
const DEPLOYS: &str = "Spawn's own deploys (deploy/deploy.sh)";

pub(crate) const USAGE: &str = "usage: spawn verify <mission>/<objective> --by <name> --how <text> \
                     --result pass|fail\n       spawn verify list";

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let Some(first) = rest.first() else {
        return Err(USAGE.to_string());
    };
    let answer = if first == "list" {
        if let Some(word) = rest.get(1) {
            return Err(format!("unexpected argument {word}\n{USAGE}"));
        }
        let store = crate::open_store()?;
        list(
            &store.verification_facts().map_err(|e| e.to_string())?,
            now_ms(),
        )
    } else {
        let rec = record(first, &Flags::parse(&rest[1..])?)?;
        let event = crate::open_store()?
            .verification_record(&rec)
            .map_err(|e| e.to_string())?;
        json!({
            "event": event,
            "objective": name(
                rec["mission"].as_i64().unwrap_or_default(),
                rec["objective"].as_i64().unwrap_or_default(),
            )
        })
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).unwrap_or_else(|_| "{}".to_string())
    );
    Ok(0)
}

fn record(objective: &str, flags: &Flags) -> Result<Value, String> {
    let (mission, objective) = parse_name(objective)?;
    if let Some(other) = flags.names().find(|f| !["by", "how", "result"].contains(f)) {
        return Err(format!("unknown flag --{other}\n{USAGE}"));
    }
    let req = |f: &str| {
        flags
            .get(f)
            .ok_or_else(|| format!("--{f} is required\n{USAGE}"))
    };
    let (by, how, result) = (req("by")?, req("how")?, req("result")?);
    if result != "pass" && result != "fail" {
        return Err(format!("--result is pass or fail, not '{result}'"));
    }
    Ok(json!({
        "type": "objective.verified", "mission": mission, "objective": objective,
        "by": by, "how": how, "result": result,
    }))
}

pub(crate) fn parse_name(text: &str) -> Result<(i64, i64), String> {
    let refused = || {
        format!("an objective is named <mission>/<objective>, whole numbers from 1, not '{text}'")
    };
    let (mission, objective) = text.split_once('/').ok_or_else(refused)?;
    let num = |part: &str, most: i64| {
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<i64>().ok().filter(|n| (1..=most).contains(n)))
            .flatten()
    };
    match (num(mission, i64::MAX), num(objective, i64::from(i32::MAX))) {
        (Some(m), Some(o)) => Ok((m, o)),
        _ => Err(refused()),
    }
}

pub(crate) fn name(mission: i64, objective: i64) -> String {
    format!("{mission}/{objective:03}")
}

pub(crate) fn list(facts: &Value, now_ms: i64) -> Value {
    let verifications = facts["verifications"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut unverified = Vec::new();
    let mut older = 0_u64;
    for landing in facts["landings"].as_array().into_iter().flatten() {
        let landed_ms = landing["landed_ms"].as_i64().unwrap_or_default();
        let last = verifications
            .iter()
            .filter(|s| {
                s["mission"] == landing["mission"]
                    && s["objective"] == landing["objective"]
                    && s["at_ms"].as_i64().unwrap_or_default() > landed_ms
            })
            .max_by_key(|s| s["at_ms"].as_i64().unwrap_or_default());
        if last.is_some_and(|s| s["result"] == "pass") {
            continue;
        }
        if landed_ms < LISTED_SINCE_MS {
            older += 1;
            continue;
        }
        let age_ms = now_ms.saturating_sub(landed_ms).max(0);
        unverified.push(json!({
            "objective": name(
                landing["mission"].as_i64().unwrap_or_default(),
                landing["objective"].as_i64().unwrap_or_default(),
            ),
            "task": landing["task"],
            "landed_ms": landed_ms,
            "age_ms": age_ms,
            "over_a_day": age_ms >= A_DAY_MS,
            "verified_by": landing["verified_by"],
            "last": last.map_or(Value::Null, |s| json!({
                "result": s["result"], "by": s["by"], "how": s["how"], "at_ms": s["at_ms"]
            })),
        }));
    }
    unverified.sort_by_key(|e| {
        (
            e["landed_ms"].as_i64().unwrap_or_default(),
            e["task"].as_i64().unwrap_or_default(),
        )
    });
    let over_a_day = unverified
        .iter()
        .filter(|e| e["over_a_day"] == true)
        .count();
    let deploy = match facts.get("deploy") {
        Some(d) if d.is_object() => json!({
            "what": DEPLOYS, "at_ms": d["at_ms"], "head": d["head"],
            "ok": d["ok"], "reason": d["reason"],
        }),
        _ => Value::Null,
    };
    json!({
        "unverified": unverified,
        "over_a_day": over_a_day,
        "older_unverified": older,
        "listed_since_ms": LISTED_SINCE_MS,
        "deploy": deploy,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{A_DAY_MS, LISTED_SINCE_MS, list, name, parse_name, record};

    const C: i64 = LISTED_SINCE_MS;
    const H: i64 = 3_600_000;

    fn landing(m: i64, o: i64, t: i64, ms: i64) -> Value {
        json!({"mission": m, "objective": o, "task": t, "landed_ms": ms, "verified_by": null})
    }

    fn seen(m: i64, o: i64, r: &str, ms: i64) -> Value {
        json!({"mission": m, "objective": o, "result": r, "by": "lead", "how": "read it", "at_ms": ms})
    }

    fn listed(answer: &Value) -> Vec<String> {
        answer["unverified"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["objective"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    fn facts(l: &[Value], v: &[Value]) -> Value {
        json!({"landings": l, "verifications": v, "deploy": null})
    }

    #[test]
    fn verification_list_ordering_aging_and_deploy_contract() {
        let a = list(
            &facts(
                &[landing(4, 1, 10, C + H), landing(4, 2, 11, C + 2 * H)],
                &[seen(4, 1, "pass", C + 3 * H), seen(4, 2, "pass", C + H)],
            ),
            C + 10 * H,
        );
        assert_eq!(
            (
                listed(&a),
                &a["unverified"][0]["last"],
                &a["unverified"][0]["task"],
                &a["unverified"][0]["age_ms"]
            ),
            (
                vec!["4/002".into()],
                &Value::Null,
                &json!(11),
                &json!(8 * H)
            )
        );

        let b = list(
            &facts(
                &[landing(4, 1, 10, C + H), landing(4, 2, 11, C + H + 1)],
                &[
                    seen(4, 1, "pass", C + 2 * H),
                    seen(4, 2, "fail", C + 2 * H),
                    seen(4, 1, "fail", C + 3 * H),
                    seen(4, 2, "pass", C + 3 * H),
                ],
            ),
            C + 4 * H,
        );
        assert_eq!(listed(&b), ["4/001"]);
        assert_eq!(
            b["unverified"][0]["last"],
            json!({"result": "fail", "by": "lead", "how": "read it", "at_ms": C + 3 * H})
        );

        assert_eq!(
            listed(&list(
                &facts(
                    &[landing(9, 28, 1, C + 2 * H), landing(4, 28, 2, C + H)],
                    &[seen(9, 28, "pass", C + 3 * H)]
                ),
                C + 4 * H
            )),
            ["4/028"]
        );
        assert_eq!(
            listed(&list(
                &facts(
                    &[landing(9, 28, 1, C + 2 * H), landing(4, 28, 2, C + H)],
                    &[]
                ),
                C + 4 * H
            )),
            ["4/028", "9/028"]
        );

        let old = list(
            &facts(
                &[
                    landing(4, 1, 1, C - 1),
                    landing(4, 2, 2, C - 2 * H),
                    landing(4, 3, 3, C - 3 * H),
                    landing(4, 4, 4, C),
                ],
                &[seen(4, 2, "pass", C - H), seen(4, 3, "fail", C - H)],
            ),
            C + H,
        );
        assert_eq!(
            (
                listed(&old),
                &old["older_unverified"],
                &old["listed_since_ms"]
            ),
            (vec!["4/004".into()], &json!(2), &json!(C))
        );

        let now = C + 30 * H;
        let aged = list(
            &facts(
                &[
                    landing(4, 1, 1, now - A_DAY_MS),
                    landing(4, 2, 2, now - A_DAY_MS + 1),
                ],
                &[],
            ),
            now,
        );
        assert_eq!(
            (
                &aged["unverified"][0]["over_a_day"],
                &aged["unverified"][1]["over_a_day"],
                &aged["over_a_day"]
            ),
            (&json!(true), &json!(false), &json!(1))
        );
    }

    #[test]
    fn verification_list_deploy_contract() {
        assert_eq!(list(&facts(&[], &[]), C)["deploy"], Value::Null);
        let mut with = facts(&[], &[]);
        with["deploy"] =
            json!({"at_ms": C, "head": "a".repeat(40), "ok": false, "reason": "the build failed"});
        assert_eq!(
            list(&with, C)["deploy"],
            json!({"what": "Spawn's own deploys (deploy/deploy.sh)", "at_ms": C, "head": "a".repeat(40), "ok": false, "reason": "the build failed"})
        );
    }

    #[test]
    fn name_and_record_flag_validation_contract() {
        assert_eq!(
            (parse_name("9/28"), parse_name("9/028")),
            (Ok((9, 28)), Ok((9, 28)))
        );
        for bad in [
            "130",
            "0/130",
            "1/0",
            "1/",
            "/1",
            "a/1",
            "1/-2",
            "1/+2",
            "1/2/3",
            " 1/2",
            "1/2147483648",
        ] {
            assert!(parse_name(bad).is_err(), "{bad}");
        }
        assert_eq!(
            (name(9, 28), name(4, 1133)),
            ("9/028".into(), "4/1133".into())
        );

        let fl = |w: &[&str]| {
            crate::Flags::parse(&w.iter().map(ToString::to_string).collect::<Vec<_>>()).unwrap()
        };
        assert_eq!(
            record(
                "2/028",
                &fl(&["--by", "lead", "--how", "x", "--result", "pass"])
            )
            .unwrap(),
            json!({"type": "objective.verified", "mission": 2, "objective": 28, "by": "lead", "how": "x", "result": "pass"})
        );
        for bad in [
            &["--by", "lead", "--how", "x", "--result", "maybe"][..],
            &["--by", "lead", "--result", "pass"][..],
            &[
                "--by", "lead", "--how", "x", "--result", "pass", "--at", "1",
            ][..],
        ] {
            assert!(record("2/028", &fl(bad)).is_err(), "{bad:?}");
        }
    }
}
