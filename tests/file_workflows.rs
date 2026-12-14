use nib::tools::{
    files::{ReadOptions, Workspace},
    undo::{UndoHistory, UndoTurn},
};
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[test]
fn lock_wait_is_cancelable_and_preserves_inode() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let state = tmp.path().join("state");
    let workspace = Workspace::new(&root, &state, &[]).unwrap();
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let run = workspace.run(Path::new("."), cancel.clone()).unwrap();
    run.write(Path::new("locked"), "unchanged", None).unwrap();
    let lock = fs::read_dir(state.join("locks"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock)
        .unwrap();
    file.lock().unwrap();
    for op in 0..3 {
        cancel.store(false, Ordering::Release);
        std::thread::scope(|scope| {
            let started = Instant::now();
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Release);
            });
            let error = match op {
                0 => run
                    .read(Path::new("locked"), ReadOptions::default())
                    .unwrap_err(),
                1 => run
                    .edit(Path::new("locked"), "unchanged", "edited", false, None)
                    .unwrap_err(),
                _ => run.write(Path::new("locked"), "written", None).unwrap_err(),
            };
            assert!(error.to_string().contains("canceled"));
            assert!(started.elapsed() < Duration::from_secs(3));
        });
        assert_eq!(
            fs::read_to_string(root.join("locked")).unwrap(),
            "unchanged"
        );
    }
    drop(file);
    cancel.store(false, Ordering::Release);
    run.edit(Path::new("locked"), "unchanged", "available", false, None)
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("locked")).unwrap(),
        "available"
    );
    assert_eq!(fs::read_dir(state.join("locks")).unwrap().count(), 1);
}

#[test]
fn undo_path_limit_and_interference_are_barriers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let state = tmp.path().join("state");
    let workspace = Workspace::new(&root, &state, &[]).unwrap();
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let run = workspace.run(Path::new("."), cancel.clone()).unwrap();
    let mut history = UndoHistory::default();
    let turn = std::sync::Mutex::new(UndoTurn::new(&state));
    for i in 0..257 {
        run.write(Path::new(&format!("f{i}")), "", Some(&turn))
            .unwrap();
    }
    history.finish(turn.into_inner().unwrap());
    assert!(
        history
            .undo(&workspace, &cancel)
            .unwrap()
            .reason
            .unwrap()
            .contains("limit")
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 257);
    let turn = std::sync::Mutex::new(UndoTurn::new(&state));
    run.write(Path::new("f0"), "one", Some(&turn)).unwrap();
    fs::write(root.join("f0"), "external").unwrap();
    run.edit(Path::new("f0"), "external", "two", false, Some(&turn))
        .unwrap();
    history.finish(turn.into_inner().unwrap());
    assert!(
        history
            .undo(&workspace, &cancel)
            .unwrap()
            .reason
            .unwrap()
            .contains("external")
    );
    assert_eq!(fs::read_to_string(root.join("f0")).unwrap(), "two");
}

#[test]
fn observations_transfer_without_joining_run_coverage() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let state = tmp.path().join("state");
    let workspace = Workspace::new(&root, &state, &[]).unwrap();
    let other = Workspace::new(&root, &state, &[]).unwrap();
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let run = workspace.run(Path::new("."), cancel.clone()).unwrap();
    fs::write(root.join("a"), "a\nb\n").unwrap();
    run.read(
        Path::new("a"),
        ReadOptions {
            limit: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    other.import_observations(workspace.export_observations());
    fs::write(root.join("a"), "externally modified").unwrap();
    let child = other.run(Path::new("."), cancel.clone()).unwrap();
    assert!(child.write(Path::new("a"), "stale", None).is_err());
    child.read(Path::new("a"), ReadOptions::default()).unwrap();
    assert!(
        child
            .write(Path::new("a"), "fresh", None)
            .unwrap()
            .warning
            .is_none()
    );
    assert!(run.write(Path::new("a"), "stale", None).is_err());
}

#[test]
fn latest_eight_edited_turns_are_retained_and_empty_turns_do_not_evict() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let state = tmp.path().join("state");
    let workspace = Workspace::new(&root, &state, &[]).unwrap();
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    fs::write(root.join("file"), "0").unwrap();
    let mut history = UndoHistory::default();
    for i in 1..=9 {
        let turn = std::sync::Mutex::new(UndoTurn::new(&state));
        let run = workspace.run(Path::new("."), cancel.clone()).unwrap();
        run.write(Path::new("file"), &i.to_string(), Some(&turn))
            .unwrap();
        history.finish(turn.into_inner().unwrap());
        history.finish(UndoTurn::new(&state));
    }
    for i in (1..=8).rev() {
        let result = history.undo(&workspace, &cancel).unwrap();
        assert_eq!(result.restored, [root.join("file").canonicalize().unwrap()]);
        assert_eq!(
            fs::read_to_string(root.join("file")).unwrap(),
            i.to_string()
        );
    }
    assert!(
        history
            .undo(&workspace, &cancel)
            .unwrap()
            .reason
            .unwrap()
            .starts_with("Nothing to undo")
    );
}

#[test]
fn unavailable_snapshot_storage_is_a_barrier_but_does_not_block_file_effects() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let state = tmp.path().join("state");
    let workspace = Workspace::new(&root, &state, &[]).unwrap();
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let run = workspace.run(Path::new("."), cancel.clone()).unwrap();
    let turn = std::sync::Mutex::new(UndoTurn::new(&state));
    run.write(Path::new("created"), "first", Some(&turn))
        .unwrap();
    let directory = fs::read_dir(&state)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("turn-")
        })
        .unwrap();
    fs::remove_dir_all(&directory).unwrap();
    fs::write(&directory, "obstruction").unwrap();
    run.edit(Path::new("created"), "first", "second", false, Some(&turn))
        .unwrap();
    let mut history = UndoHistory::default();
    assert!(history.finish(turn.into_inner().unwrap()));
    let result = history.undo(&workspace, &cancel).unwrap();
    assert_eq!(
        result.reason,
        Some("undo snapshot could not be read or saved")
    );
    assert_eq!(fs::read_to_string(root.join("created")).unwrap(), "second");
}
