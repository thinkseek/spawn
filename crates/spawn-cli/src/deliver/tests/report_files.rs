#![cfg(test)]

use super::super::REPORT;
use super::super::prompts::report_contract;
use super::super::reports::{
    ReportStatus, delivery_mark, inspect_report, mark_delivery, put_aside, report_status,
};
use super::{bare, marked_workspace};
use crate::dispatch::Order;

fn set_modified(path: &std::path::Path, at: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(at))
        .expect("set the modification time");
}

#[test]
fn a_report_older_than_its_delivery_is_not_collected() {
    let (root, workspace, _) = marked_workspace("older");
    let report = workspace.join(REPORT);
    let mark = workspace.join(delivery_mark("deliver-4-0").as_path());
    let sent = std::time::SystemTime::now();
    set_modified(&mark, sent);
    set_modified(&report, sent - std::time::Duration::from_secs(10));
    assert_eq!(
        inspect_report(&workspace, "deliver-4-0").into_text(),
        None,
        "left over from before"
    );
    assert_eq!(
        report_status(&workspace, "deliver-4-0"),
        ReportStatus::OlderThanDelivery
    );
    set_modified(&report, sent + std::time::Duration::from_secs(10));
    assert_eq!(
        inspect_report(&workspace, "deliver-4-0")
            .into_text()
            .as_deref(),
        Some("## Outcome\ndone")
    );
    assert_eq!(
        report_status(&workspace, "deliver-4-0"),
        ReportStatus::Collectible
    );
    std::fs::write(&report, "  \n").expect("empty report");
    set_modified(&report, sent + std::time::Duration::from_secs(10));
    assert_eq!(
        report_status(&workspace, "deliver-4-0"),
        ReportStatus::Empty
    );
    std::fs::write(&report, "## Outcome\nIn progress (draft)").expect("draft report");
    set_modified(&report, sent + std::time::Duration::from_secs(10));
    assert_eq!(
        report_status(&workspace, "deliver-4-0"),
        ReportStatus::Draft
    );
    assert!(
        inspect_report(&workspace, "deliver-4-0")
            .into_text()
            .is_some(),
        "the collector still applies the existing draft path"
    );
    std::fs::remove_file(&report).expect("remove the report");
    assert_eq!(inspect_report(&workspace, "deliver-4-0").into_text(), None);
    assert_eq!(
        report_status(&workspace, "deliver-4-0"),
        ReportStatus::Absent
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_report_is_judged_by_its_filesystems_clock_never_the_databases() {
    let (root, workspace, order) = marked_workspace("skewed");
    let report = workspace.join(REPORT);
    let mark = workspace.join(delivery_mark(&order.key).as_path());
    let is_new = || inspect_report(&workspace, &order.key).into_text().is_some();
    // The host's clock is a day behind the database's (or ahead: the
    // database is never asked): the mark and the report share it.
    let host = std::time::SystemTime::now() - std::time::Duration::from_hours(24);
    set_modified(&mark, host);
    set_modified(&report, host + std::time::Duration::from_secs(5));
    assert!(is_new());
    // A delivery planned again keeps its first mark.
    mark_delivery(&bare(&root), &order).expect("marked again");
    let kept = std::fs::metadata(&mark).and_then(|meta| meta.modified());
    assert_eq!(kept.ok(), Some(host));
    assert!(is_new());
    // No mark: the workspace was mounted after the delivery.
    std::fs::remove_file(&mark).expect("remove the mark");
    assert!(is_new());
    // A worker with no workspace yet gets none, and no error.
    let unmounted = Order {
        agent_id: "agent_worker_new".to_string(),
        ..order
    };
    mark_delivery(&bare(&root), &unmounted).expect("nothing to mark");
    assert!(!root.join("agent_worker_new").exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// The agent writes the report and the marks: a report that is a
/// symlink (to an owner's file) or a FIFO with no writer, and a mark
/// whose directory is a symlink, are refused without reading through
/// them or waiting; the report is put aside inside the workspace only.
#[test]
fn a_report_or_mark_the_agent_planted_is_refused_without_following_or_waiting() {
    let (root, workspace, order) = marked_workspace("planted");
    let report = workspace.join(REPORT);
    let secret = root.join("owner-secret.txt");
    std::fs::write(&secret, "owner only\n").expect("secret");
    std::fs::remove_file(&report).expect("remove the report");
    std::os::unix::fs::symlink(&secret, &report).expect("symlink");
    assert_eq!(
        inspect_report(&workspace, &order.key).into_text(),
        None,
        "not followed"
    );
    assert_eq!(
        report_status(&workspace, &order.key),
        ReportStatus::Unreadable
    );

    std::fs::remove_file(&report).expect("remove the symlink");
    let made = std::process::Command::new("mkfifo")
        .arg(&report)
        .status()
        .expect("mkfifo");
    assert!(made.success());
    let started = std::time::Instant::now();
    assert_eq!(
        inspect_report(&workspace, &order.key).into_text(),
        None,
        "a FIFO is no report"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "the read waited on the FIFO"
    );
    std::fs::remove_file(&report).expect("remove the FIFO");

    // Marks whose directory is a symlink to a directory outside.
    let outside = root.join("outside");
    std::fs::create_dir_all(&outside).expect("outside");
    let marks = workspace.join(".spawn/deliveries");
    std::fs::remove_dir_all(&marks).expect("remove the marks");
    std::os::unix::fs::symlink(&outside, &marks).expect("symlink");
    assert!(mark_delivery(&bare(&root), &order).is_err(), "refused");
    assert_eq!(std::fs::read_dir(&outside).expect("outside").count(), 0);

    // A report put aside where `.spawn/reports` is a symlink outside:
    // removed, never moved through it.
    std::fs::write(&report, "## Outcome\ndone").expect("report");
    std::os::unix::fs::symlink(&outside, workspace.join(".spawn/reports")).expect("symlink");
    put_aside(&workspace, 4);
    assert!(!report.exists(), "the report is gone from its place");
    assert_eq!(std::fs::read_dir(&outside).expect("outside").count(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_report_contract_names_the_report_file() {
    assert!(report_contract().starts_with(
        "When the task is finished, or you cannot go on, write `.spawn/report.md` at the root"
    ));
}
