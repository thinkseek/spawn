#![cfg(test)]

use super::{EpisodeObjective, EpisodePredecessor, TaskOrigin, assert_episode_err, base_episode};

#[test]
fn episode_predecessor_and_objective_refuse_impossible_combinations() {
    let none = base_episode();
    assert_eq!(none.predecessor(), Ok(None));
    assert_eq!(none.objective_target(), Ok(None));

    let mut single = base_episode();
    single.reissue_of = Some(5);
    assert_eq!(
        single.predecessor(),
        Ok(Some(EpisodePredecessor::Reissue { of: 5 }))
    );
    assert_eq!(EpisodePredecessor::Reissue { of: 5 }.of(), 5);
    single.reissue_of = None;
    single.reassign_of = Some(6);
    assert_eq!(
        single.predecessor(),
        Ok(Some(EpisodePredecessor::Reassign { of: 6 }))
    );
    assert_eq!(EpisodePredecessor::Reassign { of: 6 }.of(), 6);
    single.reassign_of = None;
    single.continues = Some(7);
    assert_eq!(
        single.predecessor(),
        Ok(Some(EpisodePredecessor::Continuation { of: 7 }))
    );
    assert_eq!(EpisodePredecessor::Continuation { of: 7 }.of(), 7);

    for (mask, first, second) in [
        (0b011, "reissue_of", "reassign_of"),
        (0b101, "reissue_of", "continues"),
        (0b110, "reassign_of", "continues"),
        (0b111, "reissue_of", "reassign_of"),
    ] {
        let mut bad = base_episode();
        if mask & 0b001 != 0 {
            bad.reissue_of = Some(1);
        }
        if mask & 0b010 != 0 {
            bad.reassign_of = Some(2);
        }
        if mask & 0b100 != 0 {
            bad.continues = Some(3);
        }
        assert_episode_err(
            bad.predecessor(),
            &format!("`{first}` and `{second}` name two predecessors"),
        );
    }

    assert_eq!(EpisodePredecessor::from_task_origin(TaskOrigin::New), None);
    assert_eq!(
        EpisodePredecessor::from_task_origin(TaskOrigin::Duplicate { of: 4 }),
        None
    );
    assert_eq!(
        EpisodePredecessor::from_task_origin(TaskOrigin::Reissue { of: 5 }),
        Some(EpisodePredecessor::Reissue { of: 5 })
    );
    assert_eq!(
        EpisodePredecessor::from_task_origin(TaskOrigin::Reassign { of: 6 }),
        Some(EpisodePredecessor::Reassign { of: 6 })
    );
    assert_eq!(
        EpisodePredecessor::from_task_origin(TaskOrigin::Continuation { of: 7 }),
        Some(EpisodePredecessor::Continuation { of: 7 })
    );

    let mut obj = base_episode();
    obj.objective = Some(2);
    assert_eq!(
        obj.objective_target(),
        Ok(Some(EpisodeObjective {
            index: 2,
            scenario: None
        }))
    );
    obj.scenario = Some("/s.sh".to_string());
    assert_eq!(
        obj.objective_target(),
        Ok(Some(EpisodeObjective {
            index: 2,
            scenario: Some("/s.sh")
        }))
    );
    obj.objective = None;
    assert_episode_err(obj.objective_target(), "`scenario` without `objective`");
}
