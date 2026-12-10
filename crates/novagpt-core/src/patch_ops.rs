//! Guarded application of a single ordinary unified diff.
use crate::{FileWriteRequest, NovaError, NovaResult, WorkspaceRegistry};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Component, Path},
    process::{Command, Stdio},
};

const MAX_PATCH_BYTES: usize = 200_000;

#[derive(Debug, Serialize)]
pub struct PatchResult {
    pub paths: Vec<String>,
    pub changed: bool,
    pub bytes: u64,
}

pub fn patch_target(patch: &str) -> NovaResult<String> {
    if patch.len() > MAX_PATCH_BYTES || patch.is_empty() {
        return Err(NovaError::InvalidInput("Patch missing or too large".into()));
    }
    let mut old = None;
    let mut new = None;
    let mut git_header = None;
    let mut hunk = false;
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if git_header.is_some() {
                return Err(NovaError::InvalidInput("Multiple patch targets".into()));
            }
            let mut fields = rest.split_whitespace();
            let before = fields.next().and_then(|path| path.strip_prefix("a/"));
            let after = fields.next().and_then(|path| path.strip_prefix("b/"));
            match (before, after, fields.next()) {
                (Some(before), Some(after), None) if before == after => {
                    git_header = Some(before.to_owned());
                }
                _ => {
                    return Err(NovaError::InvalidInput(
                        "Unsupported Git patch header".into(),
                    ));
                }
            }
        } else if line.starts_with("rename ")
            || line.starts_with("copy ")
            || line.starts_with("GIT binary patch")
            || line.starts_with("Binary files ")
            || line.starts_with("new file mode")
            || line.starts_with("deleted file mode")
            || line.starts_with("old mode")
            || line.starts_with("new mode")
        {
            return Err(NovaError::InvalidInput(
                "Extended patches are not supported".into(),
            ));
        }
        if let Some(path) = line.strip_prefix("--- ") {
            if old.is_some() {
                return Err(NovaError::InvalidInput("Multiple patch targets".into()));
            }
            old = Some(
                path.strip_prefix("a/")
                    .ok_or_else(|| NovaError::InvalidInput("Expected a/ path".into()))?,
            );
        }
        if let Some(path) = line.strip_prefix("+++ ") {
            if new.is_some() {
                return Err(NovaError::InvalidInput("Multiple patch targets".into()));
            }
            new = Some(
                path.strip_prefix("b/")
                    .ok_or_else(|| NovaError::InvalidInput("Expected b/ path".into()))?,
            );
        }
        if line.starts_with("@@ ") {
            hunk = true;
        }
    }
    match (old, new, hunk) {
        (Some(before), Some(after), true)
            if before == after
                && git_header.as_deref().is_none_or(|target| target == before)
                && !before.is_empty()
                && !before.chars().any(|c| c.is_control()) =>
        {
            Ok(before.to_string())
        }
        _ => Err(NovaError::InvalidInput(
            "Expected one ordinary update diff with matching file paths".into(),
        )),
    }
}

fn apply(root: &Path, patch: &str) -> NovaResult<()> {
    // Git operates solely on the disposable snapshot, never on a live
    // workspace path that could change between its check and application.
    let mut input = tempfile::NamedTempFile::new()?;
    input.write_all(patch.as_bytes())?;
    input.as_file().sync_all()?;
    let mut child = Command::new("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "apply",
            "--no-index",
            "--whitespace=nowarn",
        ])
        .arg(input.path())
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| NovaError::InvalidInput("Git executable unavailable".into()))?;
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= std::time::Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(NovaError::InvalidInput(
                "Patch application timed out".into(),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    if !status.success() {
        return Err(NovaError::InvalidInput(
            "Patch does not apply cleanly; no changes made".into(),
        ));
    }
    Ok(())
}

impl WorkspaceRegistry {
    pub fn apply_unified_patch(&self, id: Option<&str>, patch: &str) -> NovaResult<PatchResult> {
        let relative = patch_target(patch)?;
        let patch_path = Path::new(&relative);
        if patch_path.is_absolute()
            || patch_path
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(NovaError::OutsideAllowedRoot);
        }
        let target = self.resolve(id, &relative, true)?;
        let original = self.guarded_read(id, &target, self.max_write_bytes())?;
        if original.contains(&0) || std::str::from_utf8(&original).is_err() {
            return Err(NovaError::InvalidText);
        }
        let expected = hex::encode(Sha256::digest(&original));
        let snapshot = tempfile::tempdir()?;
        let staged = snapshot.path().join(patch_path);
        if let Some(parent) = staged.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&staged, &original)?;
        apply(snapshot.path(), patch)?;
        let updated = crate::guarded_file::read_bounded(
            &mut std::fs::File::open(&staged)?,
            self.max_write_bytes(),
        )?;
        if updated.contains(&0) {
            return Err(NovaError::InvalidText);
        }
        let updated = String::from_utf8(updated).map_err(|_| NovaError::InvalidText)?;
        let receipt = self.write_file(FileWriteRequest {
            workspace_id: id,
            path: &relative,
            content: &updated,
            expected_sha256: Some(&expected),
            create_dirs: false,
        })?;
        Ok(PatchResult {
            paths: vec![relative],
            changed: true,
            bytes: receipt.bytes as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn patch_updates_one_file_and_refuses_conflict() {
        let temp = tempfile::tempdir().expect("temporary root");
        let state = WorkspaceRegistry::new(temp.path(), &[]).expect("registry");
        fs::write(temp.path().join("sample.txt"), "before\n").expect("fixture");
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1 +1 @@\n-before\n+after\n";
        assert!(state.apply_unified_patch(None, patch).is_ok());
        assert_eq!(
            fs::read_to_string(temp.path().join("sample.txt")).expect("read"),
            "after\n"
        );
        assert!(state.apply_unified_patch(None, patch).is_err());
    }

    #[test]
    fn git_style_single_file_patch_is_guarded_like_plain_unified_diff() {
        let temp = tempfile::tempdir().expect("temporary root");
        let state = WorkspaceRegistry::new(temp.path(), &[]).expect("registry");
        fs::write(temp.path().join("sample.txt"), "before\n").expect("fixture");
        let patch = "diff --git a/sample.txt b/sample.txt\nindex 1234567..89abcde 100644\n--- a/sample.txt\n+++ b/sample.txt\n@@ -1 +1 @@\n-before\n+after\n";
        assert_eq!(patch_target(patch).unwrap(), "sample.txt");
        assert!(state.apply_unified_patch(None, patch).is_ok());
        assert_eq!(
            fs::read_to_string(temp.path().join("sample.txt")).unwrap(),
            "after\n"
        );
        let mismatched = "diff --git a/other.txt b/other.txt\n--- a/sample.txt\n+++ b/sample.txt\n@@ -1 +1 @@\n-before\n+after\n";
        assert!(patch_target(mismatched).is_err());
        let multiple = format!("{patch}{patch}");
        assert!(patch_target(&multiple).is_err());
        let create = "diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hello\n";
        assert!(patch_target(create).is_err());
    }

    #[test]
    fn rejects_escape_and_multiple_files() {
        let temp = tempfile::tempdir().expect("temporary root");
        let state = WorkspaceRegistry::new(temp.path(), &[]).expect("registry");
        let escape = "--- a/../outside\n+++ b/../outside\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(matches!(
            state.apply_unified_patch(None, escape),
            Err(NovaError::OutsideAllowedRoot)
        ));
        let multiple =
            "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-a\n+b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(state.apply_unified_patch(None, multiple).is_err());
    }
}
