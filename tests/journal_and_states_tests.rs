use std::fs;

use nix_flake_bump_cascade::journal;
use nix_flake_bump_cascade::state_folder;
use nix_flake_bump_cascade::step_states::{self, FoldStep, RunIdentity};
use nix_flake_bump_cascade::steps::{StepTarget, TargetRef};
use serde_json::json;
use tempfile::TempDir;

#[test]
fn journal_reads_whole_cut_bad_and_malformed_lines() {
    let snap = json!({
        "event": "snapshot",
        "steps": [{
            "id": "a/b~1",
            "repository": "a/b",
            "branch": "bump-b",
            "targets": [{"dir": ".", "input": "c", "target": "r1"}]
        }]
    });
    let retried = json!({ "event": "retried", "step": "a/b~1" });
    let phase_done =
        json!({ "event": "phase", "step": "a/b~1", "phase": "check", "status": "done" });

    // Empty journal
    let empty = journal::read_journal("");
    assert!(empty.events.is_empty());
    assert_eq!(empty.cut, None);
    assert_eq!(empty.bad, None);
    assert_eq!(empty.malformed, None);

    // Cut trailing line (no newline)
    let phase_line = journal::event_line(&phase_done);
    let half = &phase_line[..phase_line.len() / 2];
    let cut_text = format!("{}{half}", journal::event_line(&snap));
    let cut_read = journal::read_journal(&cut_text);
    assert_eq!(cut_read.events.len(), 1);
    assert_eq!(cut_read.cut, Some(2));
    assert_eq!(cut_read.bad, None);

    // Garbled trailing line WITH newline is bad, not cut
    let bad_text = format!("{}{half}\n", journal::event_line(&snap));
    let bad_read = journal::read_journal(&bad_text);
    assert_eq!(bad_read.cut, None);
    assert_eq!(bad_read.bad, Some(2));

    // Malformed event
    let mal_text = format!(
        "{}{}",
        journal::event_line(&snap),
        journal::event_line(&json!({"event": "failed", "step": "a/b~1", "kind": "boom"}))
    );
    let mal_read = journal::read_journal(&mal_text);
    assert_eq!(mal_read.malformed.as_ref().map(|m| m.line), Some(2));

    // Round-trip append + cut recovery on disk
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let path = dir.path().join("journal.jsonl");
    assert!(fs::write(&path, &cut_text).is_ok());

    // read_events does not modify the file
    let before = fs::read_to_string(&path).unwrap_or_default();
    let ro = journal::read_events(&path);
    assert_eq!(ro.ok().and_then(|r| r.cut), Some(2));
    assert_eq!(fs::read_to_string(&path).unwrap_or_default(), before);

    // load warns and marks the cut line
    let mut warnings = Vec::new();
    let loaded = journal::load(&path, |w| warnings.push(w.to_owned()));
    assert!(loaded.is_ok());
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("line 2"));

    // Subsequent append succeeds cleanly
    assert!(journal::append(&path, &retried).is_ok());
    let after = journal::read_events(&path);
    assert!(after.is_ok());
    if let Ok(r) = after {
        assert_eq!(r.cut, None);
        assert_eq!(r.bad, None);
        assert_eq!(r.events.len(), 3);
    }
}

#[test]
fn step_states_fold_and_carry_over_across_snapshots() {
    let step1 = FoldStep {
        id: "octo/c~1".to_owned(),
        needs: vec![],
        repository: "octo/c".to_owned(),
        branch: "bump-c".to_owned(),
        targets: vec![StepTarget {
            dir: ".".to_owned(),
            input: "d".to_owned(),
            target: TargetRef::Rev("d1".to_owned()),
        }],
    };
    let step2 = FoldStep {
        id: "octo/b~1".to_owned(),
        needs: vec!["octo/c~1".to_owned()],
        repository: "octo/b".to_owned(),
        branch: "bump-b".to_owned(),
        targets: vec![StepTarget {
            dir: ".".to_owned(),
            input: "c".to_owned(),
            target: TargetRef::StepBranch {
                repository: "octo/c".to_owned(),
                branch: "bump-c".to_owned(),
            },
        }],
    };

    let live = RunIdentity {
        pid: 999,
        process_start: "1700000000".to_owned(),
    };

    // Failure in step1 blocks step2
    let events = vec![
        json!({
            "event": "snapshot",
            "steps": [
                {"id": "octo/c~1", "repository": "octo/c", "branch": "bump-c", "targets": [{"dir": ".", "input": "d", "target": "d1"}]},
                {"id": "octo/b~1", "repository": "octo/b", "branch": "bump-b", "targets": [{"dir": ".", "input": "c", "target": {"repository": "octo/c", "branch": "bump-c"}}]}
            ]
        }),
        json!({"event": "phase", "step": "octo/c~1", "phase": "check", "status": "started", "pid": 999, "process-start": "1700000000"}),
        json!({"event": "failed", "step": "octo/c~1", "kind": "check"}),
    ];

    let states = step_states::step_states(&[step1.clone(), step2.clone()], &events, Some(&live));
    assert!(states.is_ok());
    if let Ok(map) = states {
        assert_eq!(
            map.get("octo/c~1").map(|s| s.state.as_str()),
            Some("failed")
        );
        assert_eq!(
            map.get("octo/b~1").map(|s| s.state.as_str()),
            Some("blocked")
        );
        assert_eq!(
            map.get("octo/b~1").and_then(|s| s.blocked_by.clone()),
            Some(vec!["octo/c~1".to_owned()])
        );
    }

    // Carry-over across snapshots: opened PR with changed target resets to pending with reuse-pr
    let epoch_events = vec![
        json!({
            "event": "snapshot",
            "steps": [
                {"id": "octo/c~1", "repository": "octo/c", "branch": "bump-c", "targets": [{"dir": ".", "input": "d", "target": "d1"}]}
            ]
        }),
        json!({"event": "opened", "step": "octo/c~1", "pr": 42, "commit": "abc123", "url": "https://github.com/octo/c/pull/42"}),
        json!({
            "event": "snapshot",
            "steps": [
                {"id": "octo/c~1", "repository": "octo/c", "branch": "bump-c", "targets": [{"dir": ".", "input": "d", "target": "d2"}]}
            ]
        }),
    ];
    let step1_new = FoldStep {
        targets: vec![StepTarget {
            dir: ".".to_owned(),
            input: "d".to_owned(),
            target: TargetRef::Rev("d2".to_owned()),
        }],
        ..step1
    };
    let carried = step_states::step_states(&[step1_new], &epoch_events, None);
    assert!(carried.is_ok());
    if let Ok(map) = carried {
        let st = map.get("octo/c~1");
        assert_eq!(st.map(|s| s.state.as_str()), Some("pending"));
        assert_eq!(st.and_then(|s| s.reuse_pr), Some(42));
        assert_eq!(st.and_then(|s| s.next_phase.as_deref()), Some("worktree"));
    }
}

#[test]
fn state_folder_run_lock_and_bounded_check_slots() {
    let dir = TempDir::new().ok();
    let Some(dir) = dir else {
        return;
    };
    let files = state_folder::run_files(dir.path(), "spring");
    let locked = state_folder::with_run_lock(&files, "plan.yaml", "run", || {
        assert!(state_folder::live_run(&files).is_some());
        // Nested attempt in the same process is refused
        let second = state_folder::with_run_lock(&files, "plan.yaml", "run", || ());
        assert!(second.is_err());
    });
    assert!(locked.is_ok());
    assert!(state_folder::live_run(&files).is_none());

    // Check slots are bounded to MACHINE_CHECKS (2)
    let checks = state_folder::checks_dir(dir.path());
    let s1 = state_folder::take_check_slot(&checks, 10).ok().flatten();
    let s2 = state_folder::take_check_slot(&checks, 10).ok().flatten();
    let s3 = state_folder::take_check_slot(&checks, 10).ok().flatten();
    assert!(s1.is_some());
    assert!(s2.is_some());
    assert!(s3.is_none(), "third check slot must be refused");

    if let Some(slot) = s1 {
        state_folder::release_check_slot(&slot);
    }
    let s4 = state_folder::take_check_slot(&checks, 10).ok().flatten();
    assert!(s4.is_some(), "released slot should be reusable");
    if let Some(slot) = s2 {
        state_folder::release_check_slot(&slot);
    }
    if let Some(slot) = s4 {
        state_folder::release_check_slot(&slot);
    }
}
