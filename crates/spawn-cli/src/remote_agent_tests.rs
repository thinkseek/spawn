use super::next_job_id;

#[test]
fn next_job_id_mixes_pid_and_entropy_and_stays_within_sql_recover_grammar() {
    let ids: Vec<String> = (0..64).map(|_| next_job_id("agent")).collect();
    assert!(ids.windows(2).all(|pair| pair[0] != pair[1]), "{ids:?}");
    assert!(ids.iter().all(|id| {
        (8..=63).contains(&id.len())
            && id.as_bytes()[0].is_ascii_lowercase()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    }));
    let pid = std::process::id().to_string();
    assert!(ids.iter().all(|id| id.contains(&format!("-{pid}-"))));
}
