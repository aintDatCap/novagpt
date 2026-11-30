//! Local-only NoCloud seed media, built from a typed profile with a public key.
use crate::{
    VmBackend, VmError, VmManager, VmResult,
    iso::VmIso,
    provisioning::{Identity, Profile, SshPublicKey},
    run_command, validate_image_name,
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {
        for name in [
            "user-data",
            "meta-data",
            "seed.iso",
            "ubuntu-autoinstall.iso",
        ] {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

impl VmManager {
    /// Prepare a human-approved native Ubuntu Server installer. The original
    /// media remains unchanged; only the remaster is registered in the store.
    #[cfg(target_os = "linux")]
    pub async fn prepare_ubuntu_iso(
        &self,
        name: &str,
        source: &Path,
        username: &str,
        password: &crate::provisioning::PasswordHash,
    ) -> VmResult<VmIso> {
        validate_image_name(name)?;
        if self.isos()?.images.iter().any(|iso| iso.name == name) {
            return Err(VmError::Busy);
        }
        let root = self.root().join("staging");
        if fs::canonicalize(&root)? != root {
            return Err(VmError::NotOwned);
        }
        use std::os::unix::fs::DirBuilderExt;
        let path = root.join(format!("ubuntu-{}", Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let stage = Stage(path);
        let source = fs::canonicalize(source)?;
        let meta = source.symlink_metadata()?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > 32 * 1024 * 1024 * 1024 {
            return Err(VmError::InvalidData);
        }
        let output =
            crate::ubuntu_unattend::prepare_native(&source, &stage.0, username, password).await?;
        let manager = self.clone();
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || {
            let result = manager.import_iso(&name, &output);
            drop(stage);
            result
        })
        .await
        .map_err(|_| VmError::CommandFailed)?
    }

    /// Build a separate immutable, human-approved NoCloud seed ISO. Never
    /// modifies a source image, never accepts a password or executable hooks.
    /// Use a fresh seed for every instance to avoid reusing cloud-init identity.
    pub async fn create_cloud_seed(
        &self,
        name: &str,
        identity: Identity,
        key: SshPublicKey,
    ) -> VmResult<VmIso> {
        if self.backend() != VmBackend::Qemu {
            return Err(VmError::Unsupported(
                "NoCloud seed attachment currently requires QEMU",
            ));
        }
        validate_image_name(name)?;
        if self.isos()?.images.iter().any(|iso| iso.name == name) {
            return Err(VmError::Busy);
        }
        let id = Uuid::new_v4().simple().to_string();
        let rendered = Profile::NoCloud {
            identity,
            instance_id: format!("novagpt-{id}"),
            ssh_key: key,
            console_password: None,
        }
        .render()
        .map_err(|_| VmError::InvalidData)?;
        let root = self.root().join("staging");
        if fs::canonicalize(&root)? != root {
            return Err(VmError::NotOwned);
        }
        let stage = root.join(format!("cloud-{id}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&stage)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&stage)?;
        let stage = Stage(stage);
        for file in rendered.files {
            if !matches!(file.name, "user-data" | "meta-data") {
                return Err(VmError::InvalidData);
            }
            crate::write_bytes_new(&stage.0.join(file.name), file.contents.as_bytes())?;
        }
        let output = stage.0.join("seed.iso");
        fn path_arg(path: &Path) -> VmResult<String> {
            path.to_str().map(str::to_owned).ok_or(VmError::InvalidData)
        }
        let command = run_command(
            "xorriso",
            &[
                "-as".into(),
                "mkisofs".into(),
                "-volid".into(),
                "CIDATA".into(),
                "-joliet".into(),
                "-rock".into(),
                "-output".into(),
                path_arg(&output)?,
                path_arg(&stage.0.join("user-data"))?,
                path_arg(&stage.0.join("meta-data"))?,
            ],
            Duration::from_secs(30),
        )
        .await?;
        if !command.status.success() || !output.is_file() {
            return Err(VmError::CommandFailed);
        }
        let manager = self.clone();
        let name = name.to_owned();
        // Keep the staging guard alive until the verified registry copy completes.
        tokio::task::spawn_blocking(move || {
            let result = manager.import_iso(&name, &output);
            drop(stage);
            result
        })
        .await
        .map_err(|_| VmError::CommandFailed)?
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    #[tokio::test]
    async fn seed_iso_is_registered_and_contains_nocloud_files() {
        if std::process::Command::new("xorriso")
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("xorriso unavailable; live seed test skipped");
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        let vm = VmManager::new(fixture.path().join("owned")).unwrap();
        let mut wire = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        wire.extend_from_slice(&[42; 32]);
        let key = SshPublicKey::parse(&format!("ssh-ed25519 {}", STANDARD.encode(wire))).unwrap();
        let identity = Identity::new("nova", "cloud-test").unwrap();
        let iso = vm
            .create_cloud_seed("seed-test", identity.clone(), key.clone())
            .await
            .unwrap();
        assert_eq!(iso.name, "seed-test");
        assert!(iso.human_approved);
        assert!(
            vm.create_cloud_seed("seed-test", identity, key)
                .await
                .is_err()
        );
        let path = vm.verified_iso("seed-test").await.unwrap();
        let output = std::process::Command::new("xorriso")
            .args(["-indev"])
            .arg(path)
            .args(["-ls", "/"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let names = String::from_utf8_lossy(&output.stdout);
        assert!(names.contains("user-data"));
        assert!(names.contains("meta-data"));
        assert_eq!(fs::read_dir(vm.root().join("staging")).unwrap().count(), 0);
    }
}
