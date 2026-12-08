use nib::tools::files::{ReadOptions, WorkspacePaths, inspection};
use std::{fs, path::Path};

#[test]
fn caller_exclusions_apply_to_both_operations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("public"), "old\n").unwrap();
    fs::write(root.join("private"), "synthetic denied text\n").unwrap();
    let paths = WorkspacePaths::new(root, &["private".into()]).unwrap();
    let public = Path::new("public");
    let private = Path::new("private");
    assert!(inspection::read_page(&paths, private, ReadOptions::default()).is_err());
    assert!(inspection::diff_preview(&paths, public, private).is_err());
    assert!(inspection::diff_preview(&paths, private, public).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("private", root.join("alias")).unwrap();
        assert!(inspection::read_page(&paths, Path::new("alias"), ReadOptions::default()).is_err());
    }
    assert_eq!(fs::read(root.join("public")).unwrap(), b"old\n");
    assert_eq!(
        fs::read(root.join("private")).unwrap(),
        b"synthetic denied text\n"
    );
}

#[test]
fn invalid_page_options_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = WorkspacePaths::new(tmp.path(), &[]).unwrap();
    for options in [
        ReadOptions {
            offset: Some(0),
            ..Default::default()
        },
        ReadOptions {
            limit: Some(0),
            ..Default::default()
        },
        ReadOptions {
            limit: Some(2001),
            ..Default::default()
        },
        ReadOptions {
            tail: Some(2001),
            ..Default::default()
        },
        ReadOptions {
            tail: Some(0),
            ..Default::default()
        },
        ReadOptions {
            offset: Some(1),
            tail: Some(1),
            ..Default::default()
        },
    ] {
        let err = inspection::read_page(&paths, Path::new("missing"), options).unwrap_err();
        assert!(!err.to_string().contains("file not found"), "{err}");
    }
}
