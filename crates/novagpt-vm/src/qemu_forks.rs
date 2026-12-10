//! QEMU-owned writable disks, process identities, launch and socket cleanup.
use super::{VmBackend, VmError, VmInstance, VmManager, VmResult, linux_qemu, run_command};
#[cfg(target_os = "linux")]
use super::{process_identity, qmp};
use std::{fs, io::Read, path::Path, process::Stdio};
use tokio::{
    process::{Child, Command},
    time::Duration,
};

impl VmManager {
    pub(super) async fn start_qemu(
        &self,
        id: &str,
        source: &Path,
        overlay: &Path,
        cpus: u8,
        memory: u32,
    ) -> VmResult<()> {
        let output = run_command(
            "qemu-img",
            &[
                "create".into(),
                "-f".into(),
                "qcow2".into(),
                "-F".into(),
                "qcow2".into(),
                "-b".into(),
                source.display().to_string(),
                overlay.display().to_string(),
            ],
            Duration::from_secs(45),
        )
        .await?;
        if !output.status.success() {
            return Err(VmError::CommandFailed);
        }
        self.launch_qemu(id, overlay, cpus, memory).await
    }

    pub(super) fn cleanup_network_listener(&self, id: &str) -> VmResult<()> {
        for network in self.linux_options(id)?.networks {
            if let linux_qemu::VmNetwork::IsolatedListen { segment } = network {
                let socket = linux_qemu::network_socket(&self.instance_dir(id), &segment)?;
                if let Ok(meta) = socket.symlink_metadata() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::FileTypeExt;
                        if !meta.file_type().is_socket() {
                            return Err(VmError::NotOwned);
                        }
                        fs::remove_file(socket)?;
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = meta;
                        return Err(VmError::Unsupported("QEMU network sockets require Unix"));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn running_qemu_identity(
        &self,
        id: &str,
    ) -> VmResult<(Option<u32>, Option<u64>)> {
        let pid = {
            let children = self.inner.children.lock().await;
            children
                .get(id)
                .and_then(Child::id)
                .ok_or(VmError::NotOwned)?
        };
        #[cfg(target_os = "linux")]
        {
            let ticks = tokio::task::spawn_blocking(move || process_identity::start_ticks(pid))
                .await
                .map_err(|_| VmError::NotOwned)??;
            Ok((Some(pid), Some(ticks)))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            Ok((None, None))
        }
    }

    pub(super) async fn verified_orphan(&self, instance: &VmInstance) -> VmResult<bool> {
        #[cfg(target_os = "linux")]
        {
            let (Some(pid), Some(ticks)) = (instance.qemu_pid, instance.qemu_start_ticks) else {
                return Ok(false);
            };
            let dir = self.instance_dir(&instance.id);
            tokio::task::spawn_blocking(move || process_identity::verify(&dir, pid, ticks))
                .await
                .map_err(|_| VmError::NotOwned)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = instance;
            Ok(false)
        }
    }

    /// Terminate only an OS-verified survivor of this exact QEMU fork.
    /// QMP is the control channel; a stored PID alone never authorizes signals.
    #[cfg(target_os = "linux")]
    pub(super) async fn signal_verified_orphan(
        &self,
        instance: &VmInstance,
        graceful: bool,
    ) -> VmResult<()> {
        if !self.verified_orphan(instance).await? {
            return Err(VmError::NotOwned);
        }
        let socket = self.instance_dir(&instance.id).join("qmp.sock");
        use std::os::unix::fs::FileTypeExt;
        if !socket
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_socket())
        {
            return Err(VmError::NotOwned);
        }
        // For a quit request, QEMU may close the QMP socket before returning
        // an acknowledgement. The only success condition is process exit.
        let command = if graceful {
            qmp::request_powerdown(&socket).await
        } else {
            qmp::request_quit(&socket).await
        };
        let start = std::time::Instant::now();
        loop {
            if !self.verified_orphan(instance).await? {
                return Ok(());
            }
            if start.elapsed() >= Duration::from_secs(10) {
                return Err(command.err().unwrap_or(VmError::Timeout));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Re-attest the owned QCOW2 overlay before offline inspection, restoration
    /// or launch. A stopped disk must not be rebased to host-private files.
    pub(crate) async fn verify_overlay(&self, instance: &VmInstance) -> VmResult<()> {
        if instance.backend != VmBackend::Qemu {
            return Err(VmError::Unsupported("QEMU QCOW2 overlay only"));
        }
        let approved = self
            .images()?
            .images
            .into_iter()
            .find(|image| image.name == instance.image)
            .ok_or(VmError::NotFound)?;
        let dir = self.instance_dir(&instance.id);
        if fs::canonicalize(&dir)? != dir {
            return Err(VmError::NotOwned);
        }
        let disk = dir.join("disk.qcow2");
        let base = self
            .root()
            .join("images")
            .join(&approved.name)
            .join("base.qcow2");
        for file in [&disk, &base] {
            let meta = file.symlink_metadata()?;
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(VmError::NotOwned);
            }
        }
        let output = run_command(
            "qemu-img",
            &[
                "info".into(),
                "--output=json".into(),
                disk.display().to_string(),
            ],
            Duration::from_secs(15),
        )
        .await?;
        if !output.status.success() {
            return Err(VmError::InvalidData);
        }
        let info: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(|_| VmError::InvalidData)?;
        if info["format"].as_str() != Some("qcow2")
            || info["filename"].as_str() != disk.to_str()
            || info["backing-filename"].as_str() != base.to_str()
            || info["full-backing-filename"].as_str() != base.to_str()
            || info["backing-filename-format"].as_str() != Some("qcow2")
            || info.get("data-file").is_some()
            || info["encrypted"].as_bool() == Some(true)
            || info["format-specific"]["data"]["corrupt"].as_bool() == Some(true)
        {
            return Err(VmError::InvalidData);
        }
        Ok(())
    }

    pub(super) fn linux_options(&self, id: &str) -> VmResult<linux_qemu::LinuxVmOptions> {
        let file = self.instance_dir(id).join("vm.toml");
        if !file.exists() {
            return Ok(linux_qemu::LinuxVmOptions::default());
        }
        let metadata = file.symlink_metadata()?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(VmError::NotOwned);
        }
        if metadata.len() > 8_192 {
            return Err(VmError::OutputLimit);
        }
        let mut bytes = Vec::new();
        fs::File::open(file)?.take(8193).read_to_end(&mut bytes)?;
        if bytes.len() > 8_192 {
            return Err(VmError::OutputLimit);
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| VmError::InvalidData)?;
        toml::from_str(text).map_err(|_| VmError::InvalidData)
    }

    pub(super) async fn launch_qemu(
        &self,
        id: &str,
        overlay: &Path,
        cpus: u8,
        memory: u32,
    ) -> VmResult<()> {
        let dir = self.instance_dir(id);
        let options = self.linux_options(id)?;
        let instance = self.load_instance(id)?;
        let profile = self
            .images()?
            .images
            .into_iter()
            .find(|image| image.name == instance.image)
            .ok_or(VmError::NotFound)?
            .boot_profile;
        let iso = match instance.installer_iso.as_deref() {
            Some(name) => Some(self.verified_iso(name).await?),
            None => None,
        };
        // Remove only known stale, owned Unix sockets from a previously stopped fork.
        for name in ["qmp.sock", "qga.sock", "display.sock"] {
            let file = dir.join(name);
            if let Ok(meta) = file.symlink_metadata() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileTypeExt;
                    if !meta.file_type().is_socket() {
                        return Err(VmError::NotOwned);
                    }
                    fs::remove_file(&file)?;
                }
                #[cfg(not(unix))]
                {
                    let _ = meta;
                    return Err(VmError::Unsupported("QEMU managed sockets require Unix"));
                }
            }
        }
        let args = linux_qemu::build_command(
            &dir,
            overlay,
            iso.as_deref(),
            cpus,
            memory,
            profile,
            &options,
        )?;
        let mut children = self.inner.children.lock().await;
        let child = Command::new("qemu-system-x86_64")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(false)
            .spawn()?;
        // Publish ownership before the first post-spawn await; cancellation
        // during startup cannot drop an untracked persistent child.
        children.insert(id.to_owned(), child);
        drop(children);
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut children = self.inner.children.lock().await;
        if children
            .get_mut(id)
            .ok_or(VmError::NotOwned)?
            .try_wait()?
            .is_some()
        {
            children.remove(id);
            return Err(VmError::CommandFailed);
        }
        Ok(())
    }
}
