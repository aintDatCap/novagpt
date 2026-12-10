//! Explicit, local-only promotion of a powered-off installer disk into an
//! immutable reusable base. The installer VM and its checkpoints are preserved.
use crate::{
    VmBootProfile, VmError, VmImage, VmManager, VmResult, artifact_store::ArtifactStage,
    validate_image_name,
};
#[cfg(test)]
use std::fs;
use std::path::Path;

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
        let stage = ArtifactStage::image(self.root(), &request.image, self.backend())?;
        let (profile, cpus, memory_mb) = self
            .convert_installer(&request.installer, &stage.disk)
            .await?;
        let hash = stage.digest().await?;
        stage.publish_image(
            request.image,
            self.backend(),
            profile,
            cpus,
            memory_mb,
            hash,
        )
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
