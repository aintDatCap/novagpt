//! Canonical instance inventory and crash-resistant manifest publication.
use super::{
    MAX_REGISTERED_FORKS, VmError, VmInstance, VmManager, VmResult, resources, validate_id,
    validate_image_name,
};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MAX_INSTANCE_MANIFEST_BYTES: u64 = 16_384;

impl VmManager {
    /// One bounded, validated inventory for both listing and admission.
    pub(super) fn owned_instances(&self) -> VmResult<Vec<VmInstance>> {
        let parent = self.instance_parent()?;
        let mut instances = Vec::new();
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                return Err(VmError::NotOwned);
            }
            let name = entry.file_name();
            let id = name.to_str().ok_or(VmError::NotOwned)?;
            if instances.len() >= MAX_REGISTERED_FORKS {
                return Err(VmError::OutputLimit);
            }
            instances.push(self.load_instance(id)?);
        }
        instances.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(instances)
    }

    pub(super) fn instance_parent(&self) -> VmResult<PathBuf> {
        let parent = self.root().join("instances");
        if fs::canonicalize(&parent)? != parent {
            return Err(VmError::NotOwned);
        }
        Ok(parent)
    }

    pub(super) fn load_instance(&self, id: &str) -> VmResult<VmInstance> {
        validate_id(id)?;
        let dir = self.instance_parent()?.join(id);
        let meta = dir.symlink_metadata().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                VmError::NotFound
            } else {
                error.into()
            }
        })?;
        if !meta.is_dir() || meta.file_type().is_symlink() || fs::canonicalize(&dir)? != dir {
            return Err(VmError::NotOwned);
        }
        let file = dir.join("instance.json");
        let meta = file.symlink_metadata().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                VmError::NotFound
            } else {
                error.into()
            }
        })?;
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.len() > MAX_INSTANCE_MANIFEST_BYTES
        {
            return Err(VmError::InvalidData);
        }
        let mut data = Vec::new();
        fs::File::open(file)?
            .take(MAX_INSTANCE_MANIFEST_BYTES + 1)
            .read_to_end(&mut data)?;
        if data.len() as u64 > MAX_INSTANCE_MANIFEST_BYTES {
            return Err(VmError::InvalidData);
        }
        let instance: VmInstance =
            serde_json::from_slice(&data).map_err(|_| VmError::InvalidData)?;
        if instance.id != id || instance.backend != self.inner.backend {
            return Err(VmError::NotOwned);
        }
        validate_image_name(&instance.image)?;
        resources(instance.cpus, instance.memory_mb)?;
        Ok(instance)
    }
}

pub(super) fn is_staged_manifest(name: &str) -> bool {
    name.strip_prefix(".instance-")
        .and_then(|s| s.strip_suffix(".next"))
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn check_directory(dir: &Path, instance: &VmInstance) -> VmResult<()> {
    validate_id(&instance.id)?;
    if dir.file_name().and_then(|n| n.to_str()) != Some(instance.id.as_str())
        || fs::canonicalize(dir)? != dir
        || !dir.symlink_metadata()?.is_dir()
    {
        return Err(VmError::NotOwned);
    }
    Ok(())
}

fn regular_manifest(path: &Path) -> VmResult<()> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_INSTANCE_MANIFEST_BYTES
    {
        return Err(VmError::InvalidData);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(VmError::NotOwned);
        }
    }
    Ok(())
}

pub(super) fn create_instance(dir: &Path, instance: &VmInstance) -> VmResult<()> {
    publish(dir, instance, false)
}

pub(super) fn save_instance(dir: &Path, instance: &VmInstance) -> VmResult<()> {
    publish(dir, instance, true)
}

fn publish(dir: &Path, instance: &VmInstance, replace: bool) -> VmResult<()> {
    check_directory(dir, instance)?;
    let bytes = serde_json::to_vec(instance).map_err(|_| VmError::InvalidData)?;
    if bytes.len() as u64 > MAX_INSTANCE_MANIFEST_BYTES {
        return Err(VmError::InvalidData);
    }
    let path = dir.join("instance.json");
    if replace {
        regular_manifest(&path)?;
    }
    let stage = dir.join(format!(".instance-{}.next", Uuid::new_v4().simple()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Never open a predictable pending name and never remove a file we
    // failed to create. An interruption leaves only a recognizable stage.
    let mut output = options.open(&stage)?;
    let result = (|| -> VmResult<()> {
        output.write_all(&bytes)?;
        output.sync_all()?;
        drop(output);
        check_directory(dir, instance)?;
        if replace {
            regular_manifest(&path)?;
            fs::rename(&stage, &path)?;
        } else {
            // Atomic create-if-absent, including on Windows NTFS.
            fs::hard_link(&stage, &path)?;
            fs::remove_file(&stage)?;
        }
        #[cfg(unix)]
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&stage);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VmBackend, VmState};

    fn fixture() -> (tempfile::TempDir, PathBuf, VmInstance) {
        let home = tempfile::tempdir().unwrap();
        let id = "vm-0123456789abcdef";
        let dir = fs::canonicalize(home.path()).unwrap().join(id);
        fs::create_dir(&dir).unwrap();
        let instance = VmInstance {
            id: id.into(),
            image: "approved".into(),
            backend: VmBackend::host(),
            state: VmState::Stopped,
            cpus: 1,
            memory_mb: 512,
            installer_iso: None,
            qemu_pid: None,
            qemu_start_ticks: None,
        };
        (home, dir, instance)
    }

    #[test]
    fn exclusive_creation_and_atomic_replacement_ignore_interrupted_stage() {
        let (_home, dir, mut instance) = fixture();
        create_instance(&dir, &instance).unwrap();
        let stale = dir.join(".instance-00000000000000000000000000000000.next");
        fs::write(&stale, b"incomplete").unwrap();
        instance.state = VmState::Running;
        assert!(create_instance(&dir, &instance).is_err());
        let before: VmInstance =
            serde_json::from_slice(&fs::read(dir.join("instance.json")).unwrap()).unwrap();
        assert_eq!(before.state, VmState::Stopped);
        save_instance(&dir, &instance).unwrap();
        let after: VmInstance =
            serde_json::from_slice(&fs::read(dir.join("instance.json")).unwrap()).unwrap();
        assert_eq!(after.state, VmState::Running);
        assert_eq!(fs::read(stale).unwrap(), b"incomplete");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn redirected_pending_and_manifest_never_modify_external_file() {
        let (home, dir, instance) = fixture();
        let outside = home.path().join("outside");
        fs::write(&outside, b"unchanged").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("instance.next")).unwrap();
        create_instance(&dir, &instance).unwrap();
        save_instance(&dir, &instance).unwrap();
        fs::remove_file(dir.join("instance.json")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("instance.json")).unwrap();
        assert!(save_instance(&dir, &instance).is_err());
        assert_eq!(fs::read(outside).unwrap(), b"unchanged");
    }
}
