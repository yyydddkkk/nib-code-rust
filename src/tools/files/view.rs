use super::{RunFiles, bounded_read, check_cancel};
use crate::image::{self, Image};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{fs, io::ErrorKind, path::Path};

#[derive(Debug)]
pub enum PreparedView {
    Ready(Image),
    Refused(String),
}

impl PreparedView {
    /// Tool-visible fields only, never the Session storage path or pixels.
    pub fn metadata(&self) -> Value {
        match self {
            Self::Ready(image) => json!({
                "ok": true, "path": image.name, "width": image.width,
                "height": image.height, "bytes": image.bytes,
            }),
            Self::Refused(error) => json!({"ok": false, "error": error}),
        }
    }
}

impl RunFiles {
    /// Prepare one explicit workspace image. The caller supplies trusted Session
    /// storage, enforces the Run attachment limit and transfers ownership before
    /// publishing success. Argument, authority and cancellation errors are not refusals.
    pub fn prepare_view(
        &self,
        args: &Value,
        vision: bool,
        image_dir: &Path,
    ) -> Result<PreparedView> {
        let name = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("expected {{ path: string }}"))?;
        check_cancel(&self.cancel)?;
        if !vision {
            return Ok(PreparedView::Refused(
                "the current model does not support image input".into(),
            ));
        }
        ensure!(image_dir.is_absolute(), "image directory must be absolute");
        let path = self.resolve(Path::new(name))?;
        let data = {
            let _lock = self.workspace.lock(&path, &self.cancel)?;
            ensure!(
                self.resolve(&path)? == path,
                "path changed while waiting for lock"
            );
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Ok(PreparedView::Refused("file not found".into()));
                }
                Err(e) => return Ok(PreparedView::Refused(e.to_string())),
                Ok(m) if !m.is_file() => return Ok(PreparedView::Refused("not a file".into())),
                Ok(m) if m.len() > image::MAX_BYTES as u64 => {
                    return Ok(PreparedView::Refused("image is larger than 5 MB".into()));
                }
                Ok(_) => {}
            }
            match bounded_read(&path, image::MAX_BYTES as u64) {
                Ok(data) => data,
                Err(_) => return Ok(PreparedView::Refused("could not read image".into())),
            }
        };
        check_cancel(&self.cancel)?;
        let stored = image::store(image_dir, name, &data);
        check_cancel(&self.cancel)?;
        Ok(match stored {
            Ok(image) => PreparedView::Ready(image),
            Err(e) => PreparedView::Refused(e.to_string()),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tools::files::Workspace;
    use std::{os::unix::fs::symlink, path::PathBuf, sync::atomic::Ordering};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x02\x80\0\0\x01\xe0";

    fn setup() -> (tempfile::TempDir, RunFiles, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("work");
        fs::create_dir_all(root.join("sub")).unwrap();
        let state = tmp.path().join("state");
        let workspace = Workspace::new(&root, &state, &["private".into()]).unwrap();
        let run = workspace.run(Path::new("sub"), Default::default()).unwrap();
        (tmp, run, state.join("abc.images"))
    }

    #[test]
    fn owns_stored_image_and_reports_only_original_path_and_dimensions() {
        let (_tmp, run, dir) = setup();
        let source = run.cwd().join("shot.png");
        fs::write(&source, PNG).unwrap();
        let args = json!({"path":"./shot.png","ignored":true});
        let view = run.prepare_view(&args, true, &dir).unwrap();
        fs::remove_file(source).unwrap();
        assert_eq!(
            view.metadata(),
            json!({"ok":true,"path":"./shot.png","width":640,"height":480,"bytes":PNG.len()})
        );
        let PreparedView::Ready(image) = view else {
            panic!("expected attachment")
        };
        assert_eq!(image.media_type, "image/png");
        assert_eq!(image.path.parent(), Some(dir.as_path()));
        assert_eq!(fs::read(&image.path).unwrap(), PNG);
        assert!(image.validate(PNG));
        assert!(run.workspace.export_observations().is_empty());
    }

    #[test]
    fn refuses_missing_non_regular_invalid_and_oversized_sources() {
        let (_tmp, run, dir) = setup();
        fs::write(run.cwd().join("bad.png"), b"not an image").unwrap();
        fs::File::create(run.cwd().join("large"))
            .unwrap()
            .set_len(image::MAX_BYTES as u64 + 1)
            .unwrap();
        for (path, error) in [
            ("missing", "file not found"),
            (".", "not a file"),
            (
                "bad.png",
                "unsupported image: expected png, jpeg, gif or webp",
            ),
            ("large", "image is larger than 5 MB"),
        ] {
            let view = run.prepare_view(&json!({"path":path}), true, &dir).unwrap();
            assert_eq!(view.metadata(), json!({"ok":false,"error":error}));
        }
        assert!(!dir.exists());
    }

    #[test]
    fn rejects_outside_denied_and_linked_sources() {
        let (tmp, run, dir) = setup();
        let outside = tmp.path().join("outside");
        fs::write(&outside, PNG).unwrap();
        fs::write(run.paths().root().join("private"), PNG).unwrap();
        symlink(&outside, run.cwd().join("link")).unwrap();
        for path in [
            outside.to_str().unwrap(),
            "../../outside",
            "../private",
            "link",
        ] {
            let error = run
                .prepare_view(&json!({"path":path}), true, &dir)
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("outside authorized workspace or denied")
            );
        }
        assert!(!dir.exists());
    }

    #[test]
    fn arguments_then_vision_and_cancellation_before_path_access() {
        let (_tmp, run, dir) = setup();
        for args in [json!({}), json!({"path":42}), json!(["shot.png"])] {
            assert_eq!(
                run.prepare_view(&args, false, &dir)
                    .unwrap_err()
                    .to_string(),
                "expected { path: string }"
            );
        }
        let args = json!({"path":"../private"});
        assert_eq!(
            run.prepare_view(&args, false, &dir).unwrap().metadata(),
            json!({"ok":false,"error":"the current model does not support image input"})
        );
        run.cancellation().store(true, Ordering::Release);
        assert_eq!(
            run.prepare_view(&args, true, &dir).unwrap_err().to_string(),
            "canceled"
        );
        assert!(!dir.exists());
    }
}
