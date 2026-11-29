//! Explicit, local-only promotion of a powered-off installer disk into an
//! immutable reusable base. The installer VM and its checkpoints are preserved.
use crate::{
    VmBootProfile, VmError, VmImage, VmManager, VmResult, sha256_file, validate_image_name,
    write_json_new,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

// Publish only completed images, leaving failed promotions retryable.
struct PromotionStage {
    path: PathBuf,
    disk: PathBuf,
    published: bool,
}

impl PromotionStage {
    fn new(root: &Path, disk_ext: &str) -> VmResult<Self> {
        let staging = root.join("staging");
        if fs::canonicalize(&staging)? != staging {
            return Err(VmError::NotOwned);
        }
        let path = staging.join(format!("promote-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path)?;
        let disk = path.join(format!("base.{disk_ext}"));
        Ok(Self {
            path,
            disk,
            published: false,
        })
    }

    fn publish(mut self, destination: &Path) -> VmResult<()> {
        // Exclusive home lease and command lock serialize NovaGPT writers.
        match destination.symlink_metadata() {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                // Older versions left empty directories on conversion failure.
                // Never recursively delete or replace an existing image.
                fs::remove_dir(destination)?;
            }
            Ok(_) => return Err(VmError::NotOwned),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fs::rename(&self.path, destination)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for PromotionStage {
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
            permissions.set_readonly(false);
            let _ = fs::set_permissions(&self.disk, permissions);
        }
        let _ = fs::remove_file(&self.disk);
        let _ = fs::remove_file(self.path.join("manifest.json"));
        let _ = fs::remove_dir(&self.path);
    }
}

#[derive(Debug, Clone)]
pub struct VmPromoteRequest {
    pub installer: String,
    pub image: String,
}

impl VmManager {
    /// Human-approved local CLI operation, never exposed via MCP.
    ///
    /// Creates an independent flattened image, without moving, deleting or
    /// committing an ISO installer disk or any Hyper-V checkpoint.
    pub async fn promote_iso(&self, request: VmPromoteRequest) -> VmResult<VmImage> {
        validate_image_name(&request.image)?;
        if !crate::valid_name(&request.installer, 48) {
            return Err(VmError::InvalidName);
        }
        #[cfg(windows)]
        let _admin = self.local_installer_guard()?;
        let _serial = self.inner.commands.lock().await;
        let images = self.root().join("images");
        if fs::canonicalize(&images)? != images {
            return Err(VmError::NotOwned);
        }
        let dir = images.join(&request.image);
        match dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                if fs::read_dir(&dir)?.next().is_some() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "VM image already exists",
                    )
                    .into());
                }
            }
            Ok(_) => return Err(VmError::NotOwned),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let stage = PromotionStage::new(self.root(), self.backend().disk_ext())?;
        let dest = stage.disk.clone();
        let result = self.convert_installer(&request.installer, &dest).await;
        let (profile, cpus, memory_mb) = result?;
        let disk_meta = dest.symlink_metadata()?;
        if !disk_meta.is_file() || disk_meta.file_type().is_symlink() || disk_meta.len() == 0 {
            return Err(VmError::InvalidData);
        }
        let source = dest.clone();
        let hash = tokio::task::spawn_blocking(move || sha256_file(&source))
            .await
            .map_err(|_| VmError::InvalidData)??;
        let image = VmImage {
            name: request.image,
            backend: self.backend(),
            sha256: hash,
            bytes: disk_meta.len(),
            default_cpus: cpus,
            default_memory_mb: memory_mb,
            human_approved: true,
            boot_profile: profile,
        };
        // Keep the converted base read-only. The backing-file chain in each
        // instance is independent; no guest may write directly to this image.
        let mut permissions = fs::metadata(&dest)?.permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&dest, permissions)?;
        write_json_new(&stage.path.join("manifest.json"), &image)?;
        stage.publish(&dir)?;
        Ok(image)
    }

    async fn convert_installer(
        &self,
        name: &str,
        dest: &Path,
    ) -> VmResult<(VmBootProfile, u8, u32)> {
        #[cfg(windows)]
        {
            self.convert_hyperv_installer(name, dest).await
        }
        #[cfg(target_os = "linux")]
        {
            self.convert_linux_installer(name, dest).await
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = (name, dest);
            Err(VmError::Unsupported(
                "ISO image promotion is supported on Windows and Linux",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_invalid_and_duplicate_names_without_touching_other_images() {
        let temp = tempfile::tempdir().unwrap();
        let vm = VmManager::new(temp.path()).unwrap();
        assert!(matches!(
            vm.promote_iso(VmPromoteRequest {
                installer: "../bad".into(),
                image: "safe".into()
            })
            .await,
            Err(VmError::InvalidName)
        ));
        assert!(matches!(
            vm.promote_iso(VmPromoteRequest {
                installer: "valid".into(),
                image: "../bad".into()
            })
            .await,
            Err(VmError::InvalidName)
        ));
        fs::create_dir(vm.root().join("images").join("existing")).unwrap();
        fs::write(
            vm.root()
                .join("images")
                .join("existing")
                .join("manifest.json"),
            b"keep",
        )
        .unwrap();
        assert!(matches!(
            vm.promote_iso(VmPromoteRequest {
                installer: "valid".into(),
                image: "existing".into()
            })
            .await,
            Err(VmError::Io(_))
        ));
    }

    #[test]
    fn failed_stage_cleans_up_and_legacy_empty_directory_is_recoverable() {
        let temp = tempfile::tempdir().unwrap();
        let vm = VmManager::new(temp.path()).unwrap();
        let stage = PromotionStage::new(vm.root(), "vhdx").unwrap();
        let stage_path = stage.path.clone();
        fs::write(&stage.disk, b"partial").unwrap();
        drop(stage);
        assert!(!stage_path.exists());
        let destination = vm.root().join("images").join("legacy-empty");
        fs::create_dir(&destination).unwrap();
        let stage = PromotionStage::new(vm.root(), "vhdx").unwrap();
        fs::write(&stage.disk, b"disk").unwrap();
        fs::write(stage.path.join("manifest.json"), b"manifest").unwrap();
        stage.publish(&destination).unwrap();
        assert_eq!(fs::read(destination.join("base.vhdx")).unwrap(), b"disk");
    }

    #[tokio::test]
    async fn missing_installer_does_not_reserve_image_name() {
        let temp = tempfile::tempdir().unwrap();
        let vm = VmManager::new(temp.path()).unwrap();
        for _ in 0..2 {
            assert!(
                vm.promote_iso(VmPromoteRequest {
                    installer: "missing-installer".into(),
                    image: "retryable".into(),
                })
                .await
                .is_err()
            );
            assert!(!vm.root().join("images").join("retryable").exists());
            assert_eq!(fs::read_dir(vm.root().join("staging")).unwrap().count(), 0);
        }
    }
}
