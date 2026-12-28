use super::*;
use crate::automation::tz::utc_ms;

#[test]
fn slots_in_window_keeps_sparse_leap_day_slots_beyond_400_days() {
    let tz = TimeZoneSpec::resolve("UTC", None).expect("UTC");
    let cron = CronExpr::parse("0 0 29 2 *").expect("cron");
    let after = utc_ms(2020, 2, 28, 0, 0);
    let until = utc_ms(2024, 3, 1, 0, 0);
    let slots = cron.slots_in_window(&tz, after, until);
    let keys: Vec<&str> = slots.iter().map(|slot| slot.slot_key.as_str()).collect();
    assert!(keys.contains(&"2020-02-29T00:00@UTC"), "{keys:?}");
    assert!(keys.contains(&"2024-02-29T00:00@UTC"), "{keys:?}");
}

#[test]
fn evaluate_interval_guards_extreme_timestamp_differences() {
    let skip = evaluate_interval(1, i64::MIN, i64::MIN, i64::MAX, MisfirePolicy::Skip {}, 0)
        .expect("extreme interval stays representable");
    assert!(skip.to_fire.is_empty());
    assert!(skip.next_due_ms.is_some());

    let late = evaluate_interval(1, i64::MIN, i64::MAX, i64::MAX, MisfirePolicy::Skip {}, 0)
        .expect("max watermark fits");
    assert!(late.to_fire.is_empty());
    assert!(late.next_due_ms.is_some());
}
