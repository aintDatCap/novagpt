//! Local operator-only installer configuration. No credentials in arguments or logs.
use clap::ValueEnum;
use novagpt_vm::provisioning::{
    EraseGuestDisk, GuestDisk, Identity, KickstartDistro, PasswordHash, Profile, SshPublicKey,
};
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum InstallerOs {
    Debian,
    Fedora,
    Rocky,
    Alma,
    Arch,
    Alpine,
}
#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum Disk {
    Virtio,
    Scsi,
    Nvme,
}
impl From<Disk> for GuestDisk {
    fn from(value: Disk) -> Self {
        match value {
            Disk::Virtio => Self::Virtio,
            Disk::Scsi => Self::Scsi,
            Disk::Nvme => Self::Nvme,
        }
    }
}

fn read_small(path: &Path) -> io::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a small regular credential file",
        ));
    }
    let mut content = String::new();
    fs::File::open(path)?
        .take(4097)
        .read_to_string(&mut content)?;
    if content.len() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Credential file exceeds size limit",
        ));
    }
    Ok(content.trim_end_matches(['\r', '\n']).to_owned())
}
pub(crate) fn hash(path: &Path) -> Result<PasswordHash, Box<dyn std::error::Error>> {
    Ok(PasswordHash::parse(&read_small(path)?)?)
}
pub(crate) fn key(path: &Path) -> Result<SshPublicKey, Box<dyn std::error::Error>> {
    Ok(SshPublicKey::parse(&read_small(path)?)?)
}

pub(crate) struct Request<'a> {
    pub os: InstallerOs,
    pub username: &'a str,
    pub hostname: &'a str,
    pub disk: Option<Disk>,
    pub password_hash_file: Option<&'a Path>,
    pub ssh_public_key: Option<&'a Path>,
    pub output: &'a Path,
}
pub(crate) fn render(request: Request<'_>) -> Result<(), Box<dyn std::error::Error>> {
    let identity = Identity::new(request.username, request.hostname)?;
    let target = || {
        request
            .disk
            .map(|disk| EraseGuestDisk(disk.into()))
            .ok_or("Explicit --erase-guest-disk required")
    };
    let password = || {
        hash(
            request
                .password_hash_file
                .ok_or("A password hash file is required")?,
        )
    };
    let profile = match request.os {
        InstallerOs::Debian => Profile::Debian {
            identity,
            password: password()?,
            target: target()?,
        },
        InstallerOs::Fedora | InstallerOs::Rocky | InstallerOs::Alma => Profile::Kickstart {
            distro: match request.os {
                InstallerOs::Fedora => KickstartDistro::Fedora,
                InstallerOs::Rocky => KickstartDistro::Rocky,
                _ => KickstartDistro::Alma,
            },
            identity,
            password: password()?,
            target: target()?,
        },
        InstallerOs::Arch => Profile::ArchPreMounted {
            identity,
            password: password()?,
        },
        InstallerOs::Alpine => Profile::Alpine {
            identity,
            ssh_key: key(request
                .ssh_public_key
                .ok_or("An SSH public key file is required")?)?,
            target: target()?,
        },
    };
    let rendered = profile.render()?;
    // The operator must explicitly select a new, private output directory.
    // Never print file content (including password hashes).
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(request.output)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(request.output)?;
    for file in rendered.files {
        let path = request.output.join(file.name);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options.open(path)?;
        output.write_all(file.contents.as_bytes())?;
        output.sync_all()?;
    }
    println!(
        "Rendered {:?} configuration. No VM was started. Manual media integration and installation verification are required. Manual installer steps: {}",
        rendered.delivery, rendered.requires_manual_steps
    );
    Ok(())
}
