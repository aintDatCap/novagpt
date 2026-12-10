//! One descriptor-based regular-file boundary for guarded workspace I/O.
//! Linux uses openat2 with no symlink traversal after canonical authorization.
//! Windows pins canonical ancestors with non-delete-sharing handles and rejects
//! reparse points; other platforms validate the final handle without claiming
//! Linux's kernel-atomic ancestor-resolution guarantee.
use crate::{NovaError, NovaResult, WorkspaceRegistry, workspace::blocked};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileAccess {
    Read,
    Write,
    Update,
    CreateNew,
}

pub(crate) struct GuardedFile {
    file: fs::File,
    #[cfg(windows)]
    _ancestors: Vec<fs::File>,
}
impl std::ops::Deref for GuardedFile {
    type Target = fs::File;
    fn deref(&self) -> &Self::Target {
        &self.file
    }
}
impl std::ops::DerefMut for GuardedFile {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.file
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    fn pin_directory(path: &Path) -> NovaResult<fs::File> {
        // FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE,
        // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT.
        // Excluding delete sharing prevents rename/removal while pinned.
        let file = fs::OpenOptions::new()
            .access_mode(0x80)
            .share_mode(0x3)
            .custom_flags(0x02200000)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
            return Err(NovaError::OutsideAllowedRoot);
        }
        Ok(file)
    }

    pub(super) fn pin_directories(
        path: &Path,
        create: bool,
        root: &Path,
    ) -> NovaResult<Vec<fs::File>> {
        let mut paths: Vec<_> = path.ancestors().filter(|p| p.is_absolute()).collect();
        paths.reverse();
        let mut pinned = Vec::with_capacity(paths.len());
        for path in paths {
            let handle = match pin_directory(path) {
                Err(NovaError::Io(error))
                    if create
                        && path != root
                        && path.starts_with(root)
                        && error.kind() == std::io::ErrorKind::NotFound =>
                {
                    match fs::create_dir(path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error.into()),
                    }
                    pin_directory(path)?
                }
                other => other?,
            };
            pinned.push(handle);
        }
        Ok(pinned)
    }
}

fn relative(root: &Path, target: &Path) -> NovaResult<PathBuf> {
    let relative = target
        .strip_prefix(root)
        .map_err(|_| NovaError::OutsideAllowedRoot)?;
    if blocked(relative) {
        return Err(NovaError::BlockedPath);
    }
    Ok(if relative.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        relative.to_path_buf()
    })
}

fn checked_target(root: &Path, target: &Path, access: FileAccess) -> NovaResult<PathBuf> {
    let canonical = if access == FileAccess::Read {
        fs::canonicalize(target)?
    } else {
        // Canonicalize only the parent: the final name must never be followed
        // for mutation, even when it changes between validation and open.
        let parent = target.parent().ok_or(NovaError::OutsideAllowedRoot)?;
        fs::canonicalize(parent)?.join(target.file_name().ok_or(NovaError::OutsideAllowedRoot)?)
    };
    relative(root, &canonical)?;
    Ok(canonical)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use rustix::{
        fd::OwnedFd,
        fs::{
            AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, ResolveFlags, mkdirat, openat,
            openat2, renameat_with, statat, unlinkat,
        },
    };
    fn io(error: rustix::io::Errno) -> NovaError {
        match error {
            rustix::io::Errno::LOOP | rustix::io::Errno::XDEV | rustix::io::Errno::AGAIN => {
                NovaError::OutsideAllowedRoot
            }
            _ => NovaError::Io(error.into()),
        }
    }
    fn root_fd(root: &Path) -> NovaResult<OwnedFd> {
        // No fallback to unchecked path opens if the kernel lacks openat2.
        openat2(
            CWD,
            root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
        .map_err(io)
    }
    fn directory(root: &OwnedFd, path: &Path) -> NovaResult<OwnedFd> {
        openat2(
            root,
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )
        .map_err(io)
    }
    pub(super) fn open(root: &Path, target: &Path, access: FileAccess) -> NovaResult<fs::File> {
        let root_fd = root_fd(root)?;
        let relative = relative(root, target)?;
        let flags = match access {
            FileAccess::Read => OFlags::RDONLY,
            FileAccess::Write => OFlags::WRONLY,
            FileAccess::Update => OFlags::RDWR,
            FileAccess::CreateNew => OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        };
        let mode = if access == FileAccess::CreateNew {
            Mode::from_bits_truncate(0o666)
        } else {
            Mode::empty()
        };
        let fd = openat2(
            &root_fd,
            &relative,
            flags | OFlags::CLOEXEC | OFlags::NONBLOCK,
            mode,
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )
        .map_err(io)?;
        Ok(fd.into())
    }
    /// Stage and publish in the same pinned directory, never reopening a
    /// caller-supplied parent path between validation and rename.
    pub(super) fn publish(
        root: &Path,
        target: &Path,
        bytes: &[u8],
        overwrite: bool,
    ) -> NovaResult<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root_fd = root_fd(root)?;
        let parent = target.parent().ok_or(NovaError::OutsideAllowedRoot)?;
        let parent = directory(&root_fd, &relative(root, parent)?)?;
        let name = target.file_name().ok_or(NovaError::OutsideAllowedRoot)?;
        let check = || -> NovaResult<()> {
            match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) if !overwrite => Err(NovaError::InvalidInput(
                    "Attachment destination already exists".into(),
                )),
                Ok(stat)
                    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
                        || stat.st_nlink != 1 =>
                {
                    Err(NovaError::BlockedPath)
                }
                Ok(_) | Err(rustix::io::Errno::NOENT) => Ok(()),
                Err(error) => Err(io(error)),
            }
        };
        check()?;
        let mut stage = None;
        for _ in 0..32 {
            let name = format!(
                ".nova-import-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match openat(
                &parent,
                &name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o600),
            ) {
                Ok(fd) => {
                    stage = Some((name, fs::File::from(fd)));
                    break;
                }
                Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(io(error)),
            }
        }
        let (stage, mut file) = stage
            .ok_or_else(|| NovaError::InvalidInput("Unable to allocate attachment stage".into()))?;
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            check()?;
            let flags = if overwrite {
                RenameFlags::empty()
            } else {
                RenameFlags::NOREPLACE
            };
            renameat_with(&parent, &stage, &parent, name, flags).map_err(io)
        })();
        if result.is_err() {
            let _ = unlinkat(&parent, &stage, AtFlags::empty());
        }
        result
    }

    pub(super) fn create_parents(root: &Path, target: &Path) -> NovaResult<()> {
        let root_fd = root_fd(root)?;
        let relative = relative(root, target)?;
        let mut current = PathBuf::new();
        for component in relative.components() {
            if component == std::path::Component::CurDir {
                continue;
            }
            let parent = if current.as_os_str().is_empty() {
                Path::new(".")
            } else {
                current.as_path()
            };
            let parent_fd = directory(&root_fd, parent)?;
            match mkdirat(
                &parent_fd,
                component.as_os_str(),
                Mode::from_bits_truncate(0o777),
            ) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(io(error)),
            }
            current.push(component.as_os_str());
            directory(&root_fd, &current)?;
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
fn open_portable(target: &Path, access: FileAccess) -> NovaResult<fs::File> {
    if access != FileAccess::CreateNew {
        let meta = target.symlink_metadata()?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(NovaError::SymlinkWrite);
        }
    }
    let mut options = fs::OpenOptions::new();
    options
        .read(matches!(access, FileAccess::Read | FileAccess::Update))
        .write(access != FileAccess::Read)
        .create_new(access == FileAccess::CreateNew);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: inspect the final object, not its target.
        options.custom_flags(0x00200000).share_mode(0x3);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    Ok(options.open(target)?)
}

fn check_regular(file: &fs::File) -> NovaResult<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(NovaError::InvalidInput("Expected a regular file".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // A hard link can alias a blocked/outside inode even without symlinks.
        if metadata.nlink() != 1 {
            return Err(NovaError::BlockedPath);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0
            || winapi_util::file::information(file)?.number_of_links() != 1
            || !winapi_util::file::typ(file)?.is_disk()
        {
            return Err(NovaError::BlockedPath);
        }
    }
    Ok(())
}

impl WorkspaceRegistry {
    pub(crate) fn guarded_open(
        &self,
        id: Option<&str>,
        target: &Path,
        access: FileAccess,
    ) -> NovaResult<GuardedFile> {
        let root = self.workspace(id)?.root;
        let root = Path::new(&root);
        let canonical = checked_target(root, target, access)?;
        #[cfg(target_os = "linux")]
        let file = linux::open(root, &canonical, access)?;
        #[cfg(windows)]
        let ancestors = windows::pin_directories(
            canonical.parent().ok_or(NovaError::OutsideAllowedRoot)?,
            false,
            root,
        )?;
        #[cfg(not(target_os = "linux"))]
        let file = open_portable(&canonical, access)?;
        check_regular(&file)?;
        Ok(GuardedFile {
            file,
            #[cfg(windows)]
            _ancestors: ancestors,
        })
    }

    pub(crate) fn guarded_create_parents(&self, id: Option<&str>, target: &Path) -> NovaResult<()> {
        let root = self.workspace(id)?.root;
        let root = Path::new(&root);
        let parent = target.parent().ok_or(NovaError::OutsideAllowedRoot)?;
        let canonical = WorkspaceRegistry::canonical_target(parent)?;
        relative(root, &canonical)?;
        #[cfg(target_os = "linux")]
        linux::create_parents(root, &canonical)?;
        #[cfg(windows)]
        windows::pin_directories(&canonical, true, root)?;
        #[cfg(not(any(target_os = "linux", windows)))]
        fs::create_dir_all(&canonical)?;
        Ok(())
    }

    pub(crate) fn guarded_publish(
        &self,
        id: Option<&str>,
        target: &Path,
        bytes: &[u8],
        overwrite: bool,
    ) -> NovaResult<()> {
        let root = self.workspace(id)?.root;
        let root = Path::new(&root);
        let canonical = checked_target(root, target, FileAccess::Write)?;
        #[cfg(target_os = "linux")]
        {
            linux::publish(root, &canonical, bytes, overwrite)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let parent = canonical.parent().ok_or(NovaError::OutsideAllowedRoot)?;
            #[cfg(windows)]
            let _ancestors = windows::pin_directories(parent, false, root)?;
            let check = || -> NovaResult<()> {
                match canonical.symlink_metadata() {
                    Ok(_) if !overwrite => Err(NovaError::InvalidInput(
                        "Attachment destination already exists".into(),
                    )),
                    Ok(_) => {
                        check_regular(&open_portable(&canonical, FileAccess::Read)?)?;
                        Ok(())
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error.into()),
                }
            };
            check()?;
            let mut stage = tempfile::Builder::new()
                .prefix(".nova-import-")
                .tempfile_in(parent)?;
            stage.write_all(bytes)?;
            stage.as_file().sync_all()?;
            if checked_target(root, target, FileAccess::Write)? != canonical {
                return Err(NovaError::StaleWrite);
            }
            check()?;
            if overwrite {
                stage.persist(&canonical)
            } else {
                stage.persist_noclobber(&canonical)
            }
            .map_err(|error| error.error)?;
            Ok(())
        }
    }

    pub(crate) fn guarded_read(
        &self,
        id: Option<&str>,
        target: &Path,
        cap: usize,
    ) -> NovaResult<Vec<u8>> {
        let mut file = self.guarded_open(id, target, FileAccess::Read)?;
        read_bounded(&mut file, cap)
    }
}

pub(crate) fn read_bounded(file: &mut fs::File, cap: usize) -> NovaResult<Vec<u8>> {
    if file.metadata()?.len() > cap as u64 {
        return Err(NovaError::TooLarge(cap));
    }
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(NovaError::TooLarge(cap));
    }
    Ok(bytes)
}

pub(crate) fn replace_contents(file: &mut fs::File, bytes: &[u8]) -> NovaResult<()> {
    // All validation and CAS happen on this same open handle before mutation.
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn rejects_hardlinks_and_blocked_missing_children_of_aliases() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let source = outside.path().join("private.txt");
        fs::write(&source, "private").unwrap();
        fs::hard_link(&source, root.path().join("alias.txt")).unwrap();
        let state = WorkspaceRegistry::new(root.path(), &[]).unwrap();
        assert!(matches!(
            state.read_file(None, "alias.txt"),
            Err(NovaError::BlockedPath)
        ));
        assert!(
            state
                .write_file(crate::FileWriteRequest {
                    workspace_id: None,
                    path: "alias.txt",
                    content: "changed",
                    expected_sha256: None,
                    create_dirs: false
                })
                .is_err()
        );
        assert_eq!(fs::read_to_string(source).unwrap(), "private");
        fs::create_dir(root.path().join(".env")).unwrap();
        std::os::unix::fs::symlink(root.path().join(".env"), root.path().join("redirect")).unwrap();
        assert!(matches!(
            state.create_new_file(None, "redirect/new.txt", "no"),
            Err(NovaError::BlockedPath)
        ));
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn kernel_open_refuses_parent_swap_after_authorization() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(root.path()).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(outside.path().join("file"), b"outside").unwrap();
        let target = root.join("sub/file");
        fs::write(&target, b"inside").unwrap();
        let approved = checked_target(&root, &target, FileAccess::Write).unwrap();
        fs::rename(root.join("sub"), root.join("old")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("sub")).unwrap();
        assert!(linux::open(&root, &approved, FileAccess::Write).is_err());
        assert_eq!(fs::read(outside.path().join("file")).unwrap(), b"outside");
    }
    #[cfg(windows)]
    #[test]
    fn windows_rejects_device_stream_and_drive_relative_paths() {
        let root = tempfile::tempdir().unwrap();
        let state = WorkspaceRegistry::new(root.path(), &[]).unwrap();
        for path in [
            "NUL",
            "con.txt",
            "a.txt:private",
            "a.txt.",
            "a.txt ",
            r"C:relative",
            r"\rooted",
            "LPT1.txt",
            "COM¹",
        ] {
            assert!(
                matches!(state.resolve(None, path, true), Err(NovaError::BlockedPath)),
                "{path}"
            );
        }
    }
    #[cfg(windows)]
    #[test]
    fn windows_guards_parent_rename_and_hardlink_aliases() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let state = WorkspaceRegistry::new(root.path(), &[]).unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        fs::write(root.path().join("sub/a.txt"), b"a").unwrap();
        let target = state.resolve(None, "sub/a.txt", false).unwrap();
        let file = state.guarded_open(None, &target, FileAccess::Read).unwrap();
        assert!(fs::rename(root.path().join("sub"), root.path().join("renamed")).is_err());
        drop(file);
        fs::rename(root.path().join("sub"), root.path().join("renamed")).unwrap();
        let source = outside.path().join("original.txt");
        fs::write(&source, b"private").unwrap();
        fs::hard_link(&source, root.path().join("alias.txt")).unwrap();
        assert!(matches!(
            state.read_file(None, "alias.txt"),
            Err(NovaError::BlockedPath)
        ));
    }
}
