//! One exclusive staging/publication path for approved VM disks and ISO media.
use super::{
    VmBackend, VmBootProfile, VmError, VmImage, VmResult, validate_image_name, write_json_new,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub(super) struct ArtifactStage {
    path: PathBuf,
    destination: PathBuf,
    pub(super) disk: PathBuf,
    published: bool,
}

impl ArtifactStage {
    pub(super) fn image(root: &Path, name: &str, backend: VmBackend) -> VmResult<Self> {
        Self::new(
            root,
            "images",
            name,
            &format!("base.{}", backend.disk_ext()),
        )
    }

    pub(super) fn iso(root: &Path, name: &str) -> VmResult<Self> {
        Self::new(root, "isos", name, "installer.iso")
    }

    fn new(root: &Path, collection: &str, name: &str, filename: &str) -> VmResult<Self> {
        validate_image_name(name)?;
        let parent = root.join(collection);
        let staging = root.join("staging");
        for dir in [&parent, &staging] {
            if fs::canonicalize(dir)? != *dir {
                return Err(VmError::NotOwned);
            }
        }
        let destination = parent.join(name);
        ensure_absent(&destination)?;
        let path = staging.join(format!("artifact-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path)?;
        let disk = path.join(filename);
        Ok(Self {
            path,
            destination,
            disk,
            published: false,
        })
    }

    /// Copy and hash the same byte stream, never opening the final image path.
    pub(super) fn copy_from(&self, source: &Path, limit: u64) -> VmResult<String> {
        let mut input = fs::File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&self.disk)?;
        let mut hash = Sha256::new();
        let mut bytes = 0u64;
        let mut chunk = [0u8; 64 * 1024];
        loop {
            let read = input.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            bytes = bytes.checked_add(read as u64).ok_or(VmError::InvalidData)?;
            if bytes > limit {
                return Err(VmError::InvalidData);
            }
            output.write_all(&chunk[..read])?;
            hash.update(&chunk[..read]);
        }
        if bytes == 0 {
            return Err(VmError::InvalidData);
        }
        output.sync_all()?;
        Ok(hex::encode(hash.finalize()))
    }

    pub(super) fn metadata(&self) -> VmResult<fs::Metadata> {
        let meta = self.disk.symlink_metadata()?;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() == 0 {
            return Err(VmError::InvalidData);
        }
        Ok(meta)
    }

    pub(super) async fn digest(&self) -> VmResult<String> {
        self.metadata()?;
        let source = self.disk.clone();
        tokio::task::spawn_blocking(move || super::sha256_file(&source))
            .await
            .map_err(|_| VmError::InvalidData)?
    }

    pub(super) fn publish_image(
        self,
        name: String,
        backend: VmBackend,
        profile: VmBootProfile,
        cpus: u8,
        memory_mb: u32,
        hash: String,
    ) -> VmResult<VmImage> {
        let bytes = self.metadata()?.len();
        if backend == VmBackend::Qemu {
            super::validate_qcow2_base(&self.disk)?;
        }
        let image = VmImage {
            name,
            backend,
            sha256: hash,
            bytes,
            default_cpus: cpus,
            default_memory_mb: memory_mb,
            human_approved: true,
            boot_profile: profile,
        };
        self.publish(&image)?;
        Ok(image)
    }

    /// Only complete, synced data and its manifest enter the inventory.
    /// No legacy empty-directory cleanup and no recursive removal.
    pub(super) fn publish<T: Serialize>(mut self, manifest: &T) -> VmResult<()> {
        let mut permissions = self.metadata()?.permissions();
        fs::OpenOptions::new()
            .write(true)
            .open(&self.disk)?
            .sync_all()?;
        permissions.set_readonly(true);
        fs::set_permissions(&self.disk, permissions)?;
        write_json_new(&self.path.join("manifest.json"), manifest)?;
        ensure_absent(&self.destination)?;
        fs::rename(&self.path, &self.destination)?;
        self.published = true;
        Ok(())
    }
}

fn ensure_absent(path: &Path) -> VmResult<()> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "VM artifact already exists",
        )
        .into()),
        Ok(_) => Err(VmError::NotOwned),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

impl Drop for ArtifactStage {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        #[cfg(windows)]
        if let Ok(meta) = self.disk.symlink_metadata()
            && meta.is_file()
            && !meta.file_type().is_symlink()
        {
            let mut permissions = meta.permissions();
            // Windows read-only is a file attribute, not Unix mode bits.
            // Only the unpublished, owned staging file is made deletable.
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "Windows-only cleanup of an unpublished staging artifact"
            )]
            permissions.set_readonly(false);
            let _ = fs::set_permissions(&self.disk, permissions);
        }
        let _ = fs::remove_file(&self.disk);
        let _ = fs::remove_file(self.path.join("manifest.json"));
        let _ = fs::remove_dir(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VmManager;

    #[test]
    fn unpublished_stage_cleans_only_its_own_files_and_never_reserves_name() {
        let temp = tempfile::tempdir().unwrap();
        let vm = VmManager::new(temp.path()).unwrap();
        let stage = ArtifactStage::iso(vm.root(), "retryable").unwrap();
        let path = stage.path.clone();
        fs::write(&stage.disk, b"partial").unwrap();
        drop(stage);
        assert!(!path.exists());
        assert!(!vm.root().join("isos/retryable").exists());
    }

    #[test]
    fn existing_empty_directory_is_not_deleted_and_late_conflict_preserves_winner() {
        let temp = tempfile::tempdir().unwrap();
        let vm = VmManager::new(temp.path()).unwrap();
        let one = ArtifactStage::iso(vm.root(), "same").unwrap();
        let two = ArtifactStage::iso(vm.root(), "same").unwrap();
        fs::write(&one.disk, b"one").unwrap();
        fs::write(&two.disk, b"two").unwrap();
        one.publish(&serde_json::json!({"winner":1})).unwrap();
        assert!(two.publish(&serde_json::json!({"winner":2})).is_err());
        assert_eq!(
            fs::read(vm.root().join("isos/same/installer.iso")).unwrap(),
            b"one"
        );
        assert_eq!(fs::read_dir(vm.root().join("staging")).unwrap().count(), 0);
        let empty = vm.root().join("isos/old-empty");
        fs::create_dir(&empty).unwrap();
        assert!(ArtifactStage::iso(vm.root(), "old-empty").is_err());
        assert!(empty.is_dir());
    }

    #[test]
    fn unpublished_readonly_stage_is_removed_without_touching_published_artifact() {
        let temp = tempfile::tempdir().unwrap();
        let vm = VmManager::new(temp.path()).unwrap();
        let winner = ArtifactStage::iso(vm.root(), "published").unwrap();
        fs::write(&winner.disk, b"approved").unwrap();
        winner
            .publish(&serde_json::json!({"approved":true}))
            .unwrap();
        let stage = ArtifactStage::iso(vm.root(), "unpublished").unwrap();
        let path = stage.path.clone();
        fs::write(&stage.disk, b"partial").unwrap();
        let mut permissions = fs::metadata(&stage.disk).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&stage.disk, permissions).unwrap();
        drop(stage);
        assert!(!path.exists());
        let published = vm.root().join("isos/published/installer.iso");
        assert_eq!(fs::read(&published).unwrap(), b"approved");
        assert!(fs::metadata(published).unwrap().permissions().readonly());
    }

    #[test]
    fn oversized_copy_leaves_no_artifact_and_allows_retry() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::write(&source, b"12345").unwrap();
        let vm = VmManager::new(temp.path().join("store")).unwrap();
        let stage = ArtifactStage::iso(vm.root(), "limited").unwrap();
        assert!(stage.copy_from(&source, 4).is_err());
        drop(stage);
        let retry = ArtifactStage::iso(vm.root(), "limited").unwrap();
        assert_eq!(
            retry.copy_from(&source, 5).unwrap(),
            crate::sha256_file(&source).unwrap()
        );
    }
}
