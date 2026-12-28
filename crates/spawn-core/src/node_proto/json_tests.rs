use super::*;

#[test]
fn ordered_map_rejects_duplicates_and_keeps_insertion_order() {
    use std::fmt::Write as _;

    let map: OrderedMap<u64> = parse(br#"{"b":2,"a":1,"c":3}"#).expect("valid ordered map");
    assert_eq!(map.keys().collect::<Vec<_>>(), vec!["b", "a", "c"]);
    assert_eq!(map.get("a"), Some(&1));
    let err = parse::<OrderedMap<u64>>(br#"{"a":1,"b":2,"a":3}"#);
    assert!(err.is_err());

    let mut many = String::from("{");
    for i in 0..2_000 {
        if i > 0 {
            many.push(',');
        }
        let _ = write!(many, "\"k{i}\":{i}");
    }
    many.push('}');
    let parsed: OrderedMap<u64> = parse(many.as_bytes()).expect("many keys");
    assert_eq!(parsed.len(), 2_000);
    assert_eq!(parsed.get("k1999"), Some(&1999));
}
