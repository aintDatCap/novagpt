//! Offline environment checkpoints for owned disposable QEMU guests.
//!
//! Legacy guests use QCOW2 internal snapshots. Linux UEFI checkpoints copy
//! the owned overlay and mutable pflash together; restore atomically exchanges
//! complete instance directories. RAM and TPM state are never checkpointed.
use super::{
    VmBackend, VmBootProfile, VmError, VmManager, VmResult, VmState, run_command, valid_name,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const SNAPSHOT_NAME_MAX: usize = 64;

#[derive(Debug, Serialize)]
pub struct VmSnapshot {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct VmSnapshotList {
    pub action: &'static str,
    pub id: String,
    pub snapshots: Vec<VmSnapshot>,
}

impl VmManager {
    /// A quiescent environment checkpoint, not a test case.
    pub async fn snapshot_create(&self, id: &str, name: &str) -> VmResult<VmSnapshotList> {
        if !valid_name(name, SNAPSHOT_NAME_MAX) {
            return Err(VmError::InvalidName);
        }
        let _guard = self.inner.commands.lock().await;
        let (disk, profile) = self.snapshot_target(id).await?;
        if profile == VmBootProfile::LinuxUefi {
            return self
                .uefi_checkpoint(id, &disk, UefiAction::Create, Some(name))
                .await;
        }
        if self
            .snapshots_for_disk(&disk)
            .await?
            .contains(&name.to_string())
        {
            return Err(VmError::Busy);
        }
        qemu_snapshot(&disk, "-c", name).await?;
        let names = self.snapshots_for_disk(&disk).await?;
        if !names.contains(&name.to_string()) {
            return Err(VmError::CommandFailed);
        }
        Ok(snapshot_list(id, "snapshot_create", names))
    }

    pub async fn snapshot_list(&self, id: &str) -> VmResult<VmSnapshotList> {
        let _guard = self.inner.commands.lock().await;
        let (disk, profile) = self.snapshot_target(id).await?;
        if profile == VmBootProfile::LinuxUefi {
            return self
                .uefi_checkpoint(id, &disk, UefiAction::List, None)
                .await;
        }
        Ok(snapshot_list(
            id,
            "snapshot_list",
            self.snapshots_for_disk(&disk).await?,
        ))
    }

    pub async fn snapshot_restore(&self, id: &str, name: &str) -> VmResult<VmSnapshotList> {
        if !valid_name(name, SNAPSHOT_NAME_MAX) {
            return Err(VmError::InvalidName);
        }
        let _guard = self.inner.commands.lock().await;
        let (disk, profile) = self.snapshot_target(id).await?;
        if profile == VmBootProfile::LinuxUefi {
            return self
                .uefi_checkpoint(id, &disk, UefiAction::Restore, Some(name))
                .await;
        }
        if !self
            .snapshots_for_disk(&disk)
            .await?
            .contains(&name.to_string())
        {
            return Err(VmError::NotFound);
        }
        qemu_snapshot(&disk, "-a", name).await?;
        Ok(snapshot_list(
            id,
            "snapshot_restore",
            self.snapshots_for_disk(&disk).await?,
        ))
    }

    pub async fn snapshot_delete(&self, id: &str, name: &str) -> VmResult<VmSnapshotList> {
        if !valid_name(name, SNAPSHOT_NAME_MAX) {
            return Err(VmError::InvalidName);
        }
        let _guard = self.inner.commands.lock().await;
        let (disk, profile) = self.snapshot_target(id).await?;
        if profile == VmBootProfile::LinuxUefi {
            return self
                .uefi_checkpoint(id, &disk, UefiAction::Delete, Some(name))
                .await;
        }
        if !self
            .snapshots_for_disk(&disk)
            .await?
            .contains(&name.to_string())
        {
            return Err(VmError::NotFound);
        }
        qemu_snapshot(&disk, "-d", name).await?;
        Ok(snapshot_list(
            id,
            "snapshot_delete",
            self.snapshots_for_disk(&disk).await?,
        ))
    }

    /// Flatten an immutable reusable approved base from one offline QCOW2
    /// environment snapshot. Subagents can then fork the base by image name,
    /// sharing read-only storage without one snapshot per individual test.
    pub async fn snapshot_promote(
        &self,
        id: &str,
        snapshot: &str,
        image_name: &str,
    ) -> VmResult<crate::VmImage> {
        if !valid_name(snapshot, SNAPSHOT_NAME_MAX) {
            return Err(VmError::InvalidName);
        }
        crate::validate_image_name(image_name)?;
        let _guard = self.inner.commands.lock().await;
        let instance = self.load_instance(id)?;
        let (disk, profile) = self.snapshot_target(id).await?;
        if profile != VmBootProfile::Legacy {
            return Err(VmError::Unsupported(
                "UEFI snapshot promotion requires publishing matching firmware state",
            ));
        }
        if !self
            .snapshots_for_disk(&disk)
            .await?
            .iter()
            .any(|item| item == snapshot)
        {
            return Err(VmError::NotFound);
        }
        let images = self.root().join("images");
        if fs::canonicalize(&images)? != images {
            return Err(VmError::NotOwned);
        }
        let dir = images.join(image_name);
        fs::create_dir(&dir)?;
        let dest = dir.join("base.qcow2");
        let result = async {
            let args = vec![
                "convert".into(),
                "-f".into(),
                "qcow2".into(),
                "-l".into(),
                snapshot.to_owned(),
                "-O".into(),
                "qcow2".into(),
                disk.display().to_string(),
                dest.display().to_string(),
            ];
            let answer = run_command("qemu-img", &args, Duration::from_secs(900)).await?;
            if !answer.status.success() {
                return Err(VmError::CommandFailed);
            }
            crate::validate_qcow2_base(&dest)?;
            let metadata = dest.symlink_metadata()?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(VmError::NotOwned);
            }
            let hash_path = dest.clone();
            let hash = tokio::task::spawn_blocking(move || crate::sha256_file(&hash_path))
                .await
                .map_err(|_| VmError::InvalidData)??;
            let image = crate::VmImage {
                name: image_name.to_owned(),
                backend: VmBackend::Qemu,
                sha256: hash,
                bytes: metadata.len(),
                default_cpus: instance.cpus,
                default_memory_mb: instance.memory_mb,
                human_approved: true,
                boot_profile: VmBootProfile::Legacy,
            };
            let mut perms = metadata.permissions();
            perms.set_readonly(true);
            fs::set_permissions(&dest, perms)?;
            crate::write_json_new(&dir.join("manifest.json"), &image)?;
            Ok(image)
        }
        .await;
        if result.is_err() && !dir.join("manifest.json").exists() {
            let _ = fs::remove_file(dest);
            let _ = fs::remove_dir(dir);
        }
        result
    }

    async fn snapshot_target(&self, id: &str) -> VmResult<(PathBuf, VmBootProfile)> {
        let instance = self.load_instance(id)?;
        if instance.backend != VmBackend::Qemu {
            return Err(VmError::Unsupported(
                "Hyper-V fork checkpoints require owned checkpoint-chain lifecycle support",
            ));
        }
        let profile = self
            .images()?
            .images
            .into_iter()
            .find(|image| image.name == instance.image)
            .ok_or(VmError::NotFound)?
            .boot_profile;
        if profile == VmBootProfile::WindowsUefi {
            return Err(VmError::Unsupported(
                "TPM state cannot be checkpointed safely",
            ));
        }
        if profile == VmBootProfile::LinuxUefi
            && (!cfg!(target_os = "linux") || instance.installer_iso.is_some())
        {
            return Err(VmError::Unsupported(
                "Linux UEFI checkpoints require a Linux host and detached installer media",
            ));
        }
        // Do not trust stale process-local status after a server restart.
        // Persisted state must have been explicitly transitioned to Stopped.
        if instance.state != VmState::Stopped
            || instance.qemu_pid.is_some()
            || instance.qemu_start_ticks.is_some()
        {
            return Err(VmError::Busy);
        }
        if self.inner.children.lock().await.contains_key(id) {
            return Err(VmError::Busy);
        }
        let dir = self.instance_dir(id);
        if fs::canonicalize(&dir)? != dir {
            return Err(VmError::NotOwned);
        }
        let disk = dir.join("disk.qcow2");
        let meta = disk.symlink_metadata()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(VmError::NotOwned);
        }
        self.verify_overlay(&instance).await?;
        if profile == VmBootProfile::LinuxUefi {
            validate_live_dir(&dir)?;
        }
        Ok((disk, profile))
    }

    async fn uefi_checkpoint(
        &self,
        id: &str,
        disk: &Path,
        action: UefiAction,
        name: Option<&str>,
    ) -> VmResult<VmSnapshotList> {
        let instance = self.load_instance(id)?;
        let image = self
            .images()?
            .images
            .into_iter()
            .find(|image| image.name == instance.image)
            .ok_or(VmError::NotFound)?;
        let live = disk.parent().ok_or(VmError::NotOwned)?;
        let staging = self.root().join("staging");
        owned_dir(&staging)?;
        let store = staging.join(format!("uefi-checkpoints-{id}"));
        let base = self
            .root()
            .join("images")
            .join(&image.name)
            .join("base.qcow2");
        let base_check = base.clone();
        let approved_hash = image.sha256.clone();
        tokio::task::spawn_blocking(move || {
            owned_file(&base_check)?;
            crate::validate_qcow2_base(&base_check)?;
            if crate::sha256_file(&base_check)? != approved_hash {
                return Err(VmError::InvalidData);
            }
            Ok(())
        })
        .await
        .map_err(|_| VmError::InvalidData)??;
        verify_uefi_overlay(disk, &base).await?;
        let vars = live.join("uefi-vars.fd");
        let vars_size = owned_file(&vars)?.len();
        let template_size = fs::metadata(OVMF_VARS)?.len();
        if vars_size == 0 || vars_size != template_size {
            return Err(VmError::InvalidData);
        }
        let firmware_hash = crate::sha256_file(Path::new(OVMF_CODE))?;
        let names = uefi_names(&store)?;
        for entry in &names {
            let record = read_uefi_record(&store.join(entry))?;
            if record.id != id
                || record.name != *entry
                || record.image != image.name
                || record.base_sha256 != image.sha256
            {
                return Err(VmError::NotOwned);
            }
        }
        if let Some(name) = name {
            let checkpoint = store.join(name);
            let record = UefiRecord {
                id: id.into(),
                name: name.into(),
                image: image.name.clone(),
                base_sha256: image.sha256.clone(),
                firmware_sha256: firmware_hash,
                vars_size,
            };
            match action {
                UefiAction::Create => {
                    if names.iter().any(|entry| entry == name) {
                        return Err(VmError::Busy);
                    }
                    if !store.exists() {
                        fs::create_dir(&store)?;
                        sync_dir(&staging)?;
                    }
                    owned_dir(&store)?;
                    let stage = new_stage(&staging)?;
                    let result = async {
                        copy_owned(disk, &stage.join("disk.qcow2")).await?;
                        copy_owned(&vars, &stage.join("uefi-vars.fd")).await?;
                        crate::write_json_new(&stage.join("checkpoint.json"), &record)?;
                        verify_checkpoint(&stage, &record, &base).await?;
                        sync_dir(&stage)?;
                        fs::rename(&stage, &checkpoint)?;
                        sync_dir(&store)?;
                        sync_dir(&staging)?;
                        Ok::<(), VmError>(())
                    }
                    .await;
                    if result.is_err() && stage.exists() {
                        let _ = fs::remove_dir_all(&stage);
                    }
                    result?;
                }
                UefiAction::Restore => {
                    if !names.iter().any(|entry| entry == name) {
                        return Err(VmError::NotFound);
                    }
                    verify_checkpoint(&checkpoint, &record, &base).await?;
                    let stage = new_stage(&staging)?;
                    let prepared = async {
                        copy_owned(&checkpoint.join("disk.qcow2"), &stage.join("disk.qcow2"))
                            .await?;
                        copy_owned(
                            &checkpoint.join("uefi-vars.fd"),
                            &stage.join("uefi-vars.fd"),
                        )
                        .await?;
                        // Preserve current registry/configuration and screenshots.
                        // Stale Unix sockets are intentionally not copied.
                        for entry in fs::read_dir(live)? {
                            let entry = entry?;
                            let file = entry.file_name();
                            if file == "disk.qcow2" || file == "uefi-vars.fd" {
                                continue;
                            }
                            if entry.file_type()?.is_file() {
                                copy_owned(&entry.path(), &stage.join(file)).await?;
                            }
                        }
                        validate_live_dir(&stage)?;
                        verify_uefi_overlay(&stage.join("disk.qcow2"), &base).await?;
                        sync_dir(&stage)?;
                        sync_dir(&staging)?;
                        Ok::<(), VmError>(())
                    }
                    .await;
                    if let Err(error) = prepared {
                        let _ = fs::remove_dir_all(&stage);
                        return Err(error);
                    }
                    // Both directories contain a complete disk+VARS pair.
                    // No two-file rename window, even if the manager dies.
                    // --no-copy forbids a non-atomic fallback across filesystems.
                    atomic_exchange(live, &stage).await?;
                    sync_dir(live.parent().ok_or(VmError::NotOwned)?)?;
                    sync_dir(&staging)?;
                    fs::remove_dir_all(&stage)?;
                    sync_dir(&staging)?;
                }
                UefiAction::Delete => {
                    if !names.iter().any(|entry| entry == name) {
                        return Err(VmError::NotFound);
                    }
                    // Ownership is already checked above. A host firmware update
                    // must not prevent deletion of a now-unrestorable checkpoint.
                    let trash = staging.join(format!("uefi-transaction-{}", uuid::Uuid::new_v4()));
                    fs::rename(&checkpoint, &trash)?;
                    sync_dir(&store)?;
                    sync_dir(&staging)?;
                    fs::remove_dir_all(&trash)?;
                    if names.len() == 1 {
                        self.remove_uefi_checkpoint_store(id)?;
                    }
                    sync_dir(&staging)?;
                }
                UefiAction::List => return Err(VmError::InvalidData),
            }
        }
        Ok(snapshot_list(id, action.label(), uefi_names(&store)?))
    }

    /// Called by fork destruction after the VM has been proven stopped and
    /// owned. Never follow links or delete unrecognized checkpoint contents.
    pub(crate) fn remove_uefi_checkpoint_store(&self, id: &str) -> VmResult<()> {
        crate::validate_id(id)?;
        let staging = self.root().join("staging");
        owned_dir(&staging)?;
        let store = staging.join(format!("uefi-checkpoints-{id}"));
        let names = uefi_names(&store)?;
        for name in &names {
            let record = read_uefi_record(&store.join(name))?;
            if record.id != id || record.name != *name {
                return Err(VmError::NotOwned);
            }
        }
        if store.exists() {
            // Validate all contents before deleting any.
            fs::remove_dir_all(&store)?;
            sync_dir(&staging)?;
        }
        Ok(())
    }

    async fn snapshots_for_disk(&self, disk: &Path) -> VmResult<Vec<String>> {
        let args = vec![
            "snapshot".to_owned(),
            "-l".into(),
            disk.display().to_string(),
        ];
        let output = run_command("qemu-img", &args, Duration::from_secs(30)).await?;
        if !output.status.success() {
            return Err(VmError::CommandFailed);
        }
        let stdout = String::from_utf8(output.stdout).map_err(|_| VmError::InvalidData)?;
        Ok(parse_snapshot_list(&stdout))
    }
}

// Keep these in sync with linux_qemu's fixed OVMF pflash pair.
const OVMF_CODE: &str = "/usr/share/OVMF/x64/OVMF_CODE.4m.fd";
const OVMF_VARS: &str = "/usr/share/OVMF/x64/OVMF_VARS.4m.fd";

#[derive(Clone, Copy)]
enum UefiAction {
    Create,
    List,
    Restore,
    Delete,
}

impl UefiAction {
    fn label(self) -> &'static str {
        match self {
            Self::Create => "snapshot_create",
            Self::List => "snapshot_list",
            Self::Restore => "snapshot_restore",
            Self::Delete => "snapshot_delete",
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct UefiRecord {
    id: String,
    name: String,
    image: String,
    base_sha256: String,
    firmware_sha256: String,
    vars_size: u64,
}

fn owned_dir(path: &Path) -> VmResult<()> {
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.file_type().is_symlink() || fs::canonicalize(path)? != path {
        return Err(VmError::NotOwned);
    }
    Ok(())
}

fn owned_file(path: &Path) -> VmResult<fs::Metadata> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.file_type().is_symlink() || fs::canonicalize(path)? != path {
        return Err(VmError::NotOwned);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(VmError::NotOwned);
        }
    }
    Ok(meta)
}

fn validate_live_dir(dir: &Path) -> VmResult<()> {
    owned_dir(dir)?;
    for required in ["disk.qcow2", "uefi-vars.fd", "instance.json"] {
        owned_file(&dir.join(required))?;
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or(VmError::NotOwned)?;
        let screen = name
            .strip_prefix("screen-")
            .and_then(|s| s.strip_suffix(".png"))
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        if screen
            || matches!(
                name,
                "disk.qcow2" | "uefi-vars.fd" | "instance.json" | "vm.toml"
            )
        {
            owned_file(&entry.path())?;
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if matches!(name, "qmp.sock" | "qga.sock" | "display.sock")
                && entry.file_type()?.is_socket()
            {
                continue;
            }
        }
        // Unknown files may be TPM state or other unowned guest devices.
        return Err(VmError::NotOwned);
    }
    Ok(())
}

fn uefi_names(store: &Path) -> VmResult<Vec<String>> {
    match store.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
        Ok(_) => owned_dir(store)?,
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| VmError::NotOwned)?;
        if !valid_name(&name, SNAPSHOT_NAME_MAX) {
            return Err(VmError::NotOwned);
        }
        validate_checkpoint_dir(&entry.path())?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn validate_checkpoint_dir(dir: &Path) -> VmResult<()> {
    owned_dir(dir)?;
    for name in ["disk.qcow2", "uefi-vars.fd", "checkpoint.json"] {
        owned_file(&dir.join(name))?;
    }
    if fs::read_dir(dir)?.count() != 3 {
        return Err(VmError::NotOwned);
    }
    Ok(())
}

fn read_uefi_record(dir: &Path) -> VmResult<UefiRecord> {
    validate_checkpoint_dir(dir)?;
    let manifest = dir.join("checkpoint.json");
    if owned_file(&manifest)?.len() > 8192 {
        return Err(VmError::InvalidData);
    }
    serde_json::from_slice(&fs::read(manifest)?).map_err(|_| VmError::InvalidData)
}

async fn verify_checkpoint(dir: &Path, expected: &UefiRecord, base: &Path) -> VmResult<()> {
    let record = read_uefi_record(dir)?;
    if &record != expected || owned_file(&dir.join("uefi-vars.fd"))?.len() != record.vars_size {
        return Err(VmError::InvalidData);
    }
    verify_uefi_overlay(&dir.join("disk.qcow2"), base).await
}

async fn verify_uefi_overlay(disk: &Path, base: &Path) -> VmResult<()> {
    owned_file(disk)?;
    owned_file(base)?;
    let output = run_command(
        "qemu-img",
        &[
            "info".into(),
            "--output=json".into(),
            disk.display().to_string(),
        ],
        Duration::from_secs(30),
    )
    .await?;
    if !output.status.success() {
        return Err(VmError::CommandFailed);
    }
    let info: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|_| VmError::InvalidData)?;
    let data = &info["format-specific"]["data"];
    if info["format"].as_str() != Some("qcow2")
        || info["filename"].as_str() != disk.to_str()
        || info["backing-filename"].as_str() != base.to_str()
        || info["full-backing-filename"].as_str() != base.to_str()
        || info["backing-filename-format"].as_str() != Some("qcow2")
        || info.get("data-file").is_some()
        || data.get("data-file").is_some()
        || info["encrypted"].as_bool() == Some(true)
        || data["corrupt"].as_bool() == Some(true)
        || info
            .get("snapshots")
            .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
    {
        return Err(VmError::InvalidData);
    }
    Ok(())
}

fn new_stage(staging: &Path) -> VmResult<PathBuf> {
    let dir = staging.join(format!("uefi-transaction-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

fn sync_dir(dir: &Path) -> VmResult<()> {
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

async fn copy_owned(source: &Path, dest: &Path) -> VmResult<()> {
    let size = owned_file(source)?.len();
    // Exclusive destination; GNU cp preserves sparsity and uses a reflink
    // when supported. No live file is ever overwritten.
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    let output = run_command(
        "cp",
        &[
            "--reflink=auto".into(),
            "--sparse=always".into(),
            "--".into(),
            source.display().to_string(),
            dest.display().to_string(),
        ],
        Duration::from_secs(900),
    )
    .await?;
    if !output.status.success() || owned_file(dest)?.len() != size {
        return Err(VmError::CommandFailed);
    }
    fs::File::open(dest)?.sync_all()?;
    Ok(())
}

async fn atomic_exchange(live: &Path, stage: &Path) -> VmResult<()> {
    let output = run_command(
        "mv",
        &[
            "-T".into(),
            "--exchange".into(),
            "--no-copy".into(),
            "--".into(),
            live.display().to_string(),
            stage.display().to_string(),
        ],
        Duration::from_secs(30),
    )
    .await?;
    if !output.status.success() {
        return Err(VmError::Unsupported(
            "Atomic directory exchange unavailable; no non-atomic UEFI restore fallback",
        ));
    }
    Ok(())
}

fn snapshot_list(id: &str, action: &'static str, names: Vec<String>) -> VmSnapshotList {
    VmSnapshotList {
        action,
        id: id.to_owned(),
        snapshots: names.into_iter().map(|name| VmSnapshot { name }).collect(),
    }
}

async fn qemu_snapshot(disk: &Path, operation: &str, name: &str) -> VmResult<()> {
    let args = vec![
        "snapshot".into(),
        operation.into(),
        name.to_owned(),
        disk.display().to_string(),
    ];
    let output = run_command("qemu-img", &args, Duration::from_secs(90)).await?;
    if !output.status.success() {
        return Err(VmError::CommandFailed);
    }
    Ok(())
}

fn parse_snapshot_list(output: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut header_seen = false;
    for line in output.lines() {
        let line = line.trim();
        if line.starts_with("ID") && line.contains("TAG") {
            header_seen = true;
            continue;
        }
        if !header_seen {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let (Some(id), Some(tag)) = (parts.next(), parts.next())
            && id.bytes().all(|byte| byte.is_ascii_digit())
            && valid_name(tag, SNAPSHOT_NAME_MAX)
        {
            names.push(tag.to_owned());
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real disposable QEMU + qcow2 smoke; never inspects existing user VMs.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn qemu_fork_offline_environment_snapshots_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("blank.qcow2");
        let create = tokio::process::Command::new("qemu-img")
            .args(["create", "-f", "qcow2"])
            .arg(&source)
            .arg("32M")
            .output()
            .await
            .expect("qemu-img installed for live smoke");
        assert!(create.status.success());
        let manager = VmManager::new(temp.path().join("vm-home")).unwrap();
        manager.import_image("blank", &source, 1, 512).unwrap();
        let instance = manager
            .create(super::super::VmCreate {
                image: "blank".into(),
                cpus: None,
                memory_mb: None,
                linux_options: None,
                installer_iso: None,
            })
            .await
            .expect("start disposable QEMU");
        let id = instance.instance.id;
        let run_result = async {
            manager.stop(&id).await?;
            manager.snapshot_create(&id, "clean").await?;
            manager.snapshot_create(&id, "with-vpn").await?;
            let listed = manager.snapshot_list(&id).await?;
            assert_eq!(listed.snapshots.len(), 2);
            manager.snapshot_restore(&id, "clean").await?;
            let promoted = manager.snapshot_promote(&id, "clean", "clean-env").await?;
            assert_eq!(promoted.name, "clean-env");
            assert_eq!(manager.images()?.image_count, 2);
            manager.snapshot_delete(&id, "with-vpn").await?;
            assert_eq!(manager.snapshot_list(&id).await?.snapshots.len(), 1);
            manager.start(&id).await?;
            manager.stop(&id).await?;
            Ok::<(), VmError>(())
        }
        .await;
        // Cleanup occurs even if one of the round-trip operations fails.
        if manager.inner.children.lock().await.contains_key(&id) {
            let _ = manager.stop(&id).await;
        }
        let destroyed = manager.destroy(&id).await;
        assert!(
            run_result.is_ok(),
            "live QEMU snapshot round trip: {run_result:?}"
        );
        assert!(destroyed.is_ok(), "disposable cleanup: {destroyed:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn uefi_checkpoint_round_trip_on_disposable_overlay() {
        if !Path::new(OVMF_CODE).is_file() || !Path::new(OVMF_VARS).is_file() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("blank.qcow2");
        let output = tokio::process::Command::new("qemu-img")
            .args(["create", "-f", "qcow2"])
            .arg(&source)
            .arg("32M")
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        let manager = VmManager::new(temp.path().join("vm-home")).unwrap();
        manager
            .import_image_with_profile("uefi", &source, 1, 512, VmBootProfile::LinuxUefi)
            .unwrap();
        let id = "vm-0123456789abcdef";
        let dir = manager.instance_dir(id);
        fs::create_dir(&dir).unwrap();
        let disk = dir.join("disk.qcow2");
        let base = manager.root().join("images/uefi/base.qcow2");
        let output = tokio::process::Command::new("qemu-img")
            .args(["create", "-f", "qcow2", "-F", "qcow2", "-b"])
            .arg(&base)
            .arg(&disk)
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        crate::write_json_new(
            &dir.join("instance.json"),
            &crate::VmInstance {
                id: id.into(),
                image: "uefi".into(),
                backend: VmBackend::Qemu,
                state: VmState::Stopped,
                cpus: 1,
                memory_mb: 512,
                installer_iso: None,
                qemu_pid: None,
                qemu_start_ticks: None,
            },
        )
        .unwrap();
        crate::linux_qemu::prepare_firmware(&dir, VmBootProfile::LinuxUefi).unwrap();
        let vars = dir.join("uefi-vars.fd");
        let original = fs::read(&vars).unwrap();
        let write = |pattern: &'static str| {
            let disk = disk.clone();
            async move {
                let output = tokio::process::Command::new("qemu-io")
                    .args(["-f", "qcow2", "-c", pattern])
                    .arg(disk)
                    .output()
                    .await
                    .unwrap();
                assert!(output.status.success(), "{:?}", output);
            }
        };
        write("write -P 0x11 0 512").await;
        manager.snapshot_create(id, "first").await.unwrap();
        write("write -P 0x22 0 512").await;
        let mut modified = original.clone();
        modified[0] ^= 0xff;
        fs::write(&vars, modified).unwrap();
        match manager.snapshot_restore(id, "first").await {
            Ok(_) => {
                assert_eq!(fs::read(&vars).unwrap(), original);
                write("read -P 0x11 0 512").await;
            }
            Err(VmError::Unsupported(_)) => {
                // Older mv versions must fail without modifying either file.
                assert_ne!(fs::read(&vars).unwrap(), original);
                write("read -P 0x22 0 512").await;
            }
            Err(error) => panic!("restore failed: {error:?}"),
        }
        assert_eq!(manager.snapshot_list(id).await.unwrap().snapshots.len(), 1);
        assert!(
            manager
                .snapshot_delete(id, "first")
                .await
                .unwrap()
                .snapshots
                .is_empty()
        );
        assert!(
            !manager
                .root()
                .join("staging")
                .join(format!("uefi-checkpoints-{id}"))
                .exists()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn atomic_uefi_restore_exchanges_both_files() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live");
        let stage = temp.path().join("stage");
        for (dir, data) in [(&live, b"old"), (&stage, b"new")] {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join("disk.qcow2"), data).unwrap();
            fs::write(dir.join("uefi-vars.fd"), data).unwrap();
        }
        match atomic_exchange(&live, &stage).await {
            Ok(()) => {
                for name in ["disk.qcow2", "uefi-vars.fd"] {
                    assert_eq!(fs::read(live.join(name)).unwrap(), b"new");
                    assert_eq!(fs::read(stage.join(name)).unwrap(), b"old");
                }
            }
            Err(VmError::Unsupported(_)) => {
                for name in ["disk.qcow2", "uefi-vars.fd"] {
                    assert_eq!(fs::read(live.join(name)).unwrap(), b"old");
                }
            }
            Err(error) => panic!("unexpected exchange error: {error:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn uefi_checkpoint_rejects_unowned_files_and_links() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        for name in ["disk.qcow2", "uefi-vars.fd", "instance.json"] {
            fs::write(dir.join(name), b"owned").unwrap();
        }
        validate_live_dir(&dir).unwrap();
        fs::write(dir.join("tpm.state"), b"unowned").unwrap();
        assert!(matches!(validate_live_dir(&dir), Err(VmError::NotOwned)));
        fs::remove_file(dir.join("tpm.state")).unwrap();
        fs::remove_file(dir.join("uefi-vars.fd")).unwrap();
        symlink(dir.join("disk.qcow2"), dir.join("uefi-vars.fd")).unwrap();
        assert!(matches!(validate_live_dir(&dir), Err(VmError::NotOwned)));
    }

    #[test]
    fn parses_only_valid_qcow2_snapshot_tags() {
        let output = "Snapshot list:\nID        TAG               VM SIZE                DATE     VM CLOCK\n1         clean-ubuntu         0 B 2026-11-18 01:00\n2         vpn_gateway          0 B 2026-11-18 02:00\nnot a snapshot\n";
        assert_eq!(
            parse_snapshot_list(output),
            vec!["clean-ubuntu", "vpn_gateway"]
        );
        assert!(parse_snapshot_list("Snapshot list:\n").is_empty());
    }

    #[tokio::test]
    async fn refuses_unknown_vm_and_bad_snapshot_names() {
        let temp = tempfile::tempdir().unwrap();
        let manager = VmManager::new(temp.path()).unwrap();
        assert!(matches!(
            manager
                .snapshot_create("vm-0123456789abcdef", "../bad")
                .await,
            Err(VmError::InvalidName)
        ));
        assert!(matches!(
            manager.snapshot_list("vm-0123456789abcdef").await,
            Err(VmError::NotFound)
        ));
    }
}
