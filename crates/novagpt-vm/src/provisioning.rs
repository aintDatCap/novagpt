//! Render installer/first-boot configuration, not bootable media or installed VMs.
//! Callers must establish guest disk identity and isolate trusted installation media.
//! Password hashes are sensitive; do not log or persist these files in public manifests.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProvisioningError {
    #[error("invalid local account name")]
    Username,
    #[error("invalid hostname")]
    Hostname,
    #[error("expected a SHA-512 crypt password hash")]
    PasswordHash,
    #[error("expected an OpenSSH Ed25519 public key")]
    PublicKey,
    #[error("invalid NoCloud instance identifier")]
    InstanceId,
    #[error("invalid guest disk")]
    Disk,
    #[error("unsupported credential or installer profile")]
    Unsupported,
}

type Result<T> = std::result::Result<T, ProvisioningError>;

/// Only SHA-512 crypt, with the default round count. No plaintext, lock markers,
/// whitespace, shell metacharacters outside crypt's alphabet, or arbitrary options.
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordHash(String);

impl fmt::Debug for PasswordHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordHash([REDACTED])")
    }
}

impl PasswordHash {
    pub fn parse(value: &str) -> Result<Self> {
        fn crypt_char(b: u8) -> bool {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/')
        }
        let (salt, digest) = value
            .strip_prefix("$6$")
            .and_then(|v| v.split_once('$'))
            .ok_or(ProvisioningError::PasswordHash)?;
        if !(1..=16).contains(&salt.len())
            || digest.len() != 86
            || !salt.bytes().all(crypt_char)
            || !digest.bytes().all(crypt_char)
        {
            return Err(ProvisioningError::PasswordHash);
        }
        Ok(Self(value.to_owned()))
    }

    /// Secret-bearing value; only use for rendering or private subprocess stdin.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A canonical Ed25519 public key, stripped of comments and authorized_keys options.
/// Validate the SSH wire format (algorithm + 32-byte public key), not just base64.
#[derive(Clone, PartialEq, Eq)]
pub struct SshPublicKey(String);

impl fmt::Debug for SshPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SshPublicKey([REDACTED])")
    }
}

impl SshPublicKey {
    pub fn parse(value: &str) -> Result<Self> {
        if value.len() > 1024 || value.bytes().any(|b| b.is_ascii_control()) {
            return Err(ProvisioningError::PublicKey);
        }
        let mut fields = value.split_ascii_whitespace();
        if fields.next() != Some("ssh-ed25519") {
            return Err(ProvisioningError::PublicKey);
        }
        let encoded = fields.next().ok_or(ProvisioningError::PublicKey)?;
        let decoded = STANDARD
            .decode(encoded)
            .map_err(|_| ProvisioningError::PublicKey)?;
        if decoded.len() != 51 || !decoded.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20") {
            return Err(ProvisioningError::PublicKey);
        }
        Ok(Self(format!("ssh-ed25519 {}", STANDARD.encode(decoded))))
    }
}

/// Use a non-root identity. Hostnames are deliberately restricted to single DNS labels.
#[derive(Clone, Debug)]
pub struct Identity {
    username: String,
    hostname: String,
}

impl Identity {
    pub fn new(username: &str, hostname: &str) -> Result<Self> {
        if !(1..=32).contains(&username.len())
            || !username.as_bytes()[0].is_ascii_lowercase()
            || !username
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
            || matches!(
                username,
                "root" | "daemon" | "nobody" | "bin" | "sys" | "sync"
            )
        {
            return Err(ProvisioningError::Username);
        }
        if !(1..=63).contains(&hostname.len())
            || !hostname.as_bytes()[0].is_ascii_alphanumeric()
            || !hostname.as_bytes()[hostname.len() - 1].is_ascii_alphanumeric()
            || !hostname
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(ProvisioningError::Hostname);
        }
        Ok(Self {
            username: username.to_owned(),
            hostname: hostname.to_owned(),
        })
    }
}

/// Explicit guest disk target. Rendering cannot determine whether this is a safe
/// disk to erase. Never map a host disk through to a VM using these profiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestDisk {
    Virtio,
    Scsi,
    Nvme,
}

impl GuestDisk {
    pub const fn device(self) -> &'static str {
        match self {
            Self::Virtio => "/dev/vda",
            Self::Scsi => "/dev/sda",
            Self::Nvme => "/dev/nvme0n1",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Virtio => "vda",
            Self::Scsi => "sda",
            Self::Nvme => "nvme0n1",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KickstartDistro {
    Fedora,
    Rocky,
    Alma,
}

/// Explicit destructive intent: this is required to render any erase-disk profile.
#[derive(Clone, Copy, Debug)]
pub struct EraseGuestDisk(pub GuestDisk);

#[derive(Clone, Debug)]
pub enum Profile {
    /// Debian installer media, not Ubuntu's Subiquity.
    Debian {
        identity: Identity,
        password: PasswordHash,
        target: EraseGuestDisk,
    },
    /// Use matching full installation media with local package repositories.
    Kickstart {
        distro: KickstartDistro,
        identity: Identity,
        password: PasswordHash,
        target: EraseGuestDisk,
    },
    /// Archinstall's documented pre-mounted mode; no automatic partitioning.
    /// Requires a matching archinstall release and verified guest mounts.
    ArchPreMounted {
        identity: Identity,
        password: PasswordHash,
    },
    /// Partial setup-alpine answer file; root password and disk confirmation
    /// are intentionally not bypassed. Requires a guest operator.
    Alpine {
        identity: Identity,
        ssh_key: SshPublicKey,
        target: EraseGuestDisk,
    },
    /// Configure an existing cloud-init-enabled image at first boot.
    NoCloud {
        identity: Identity,
        instance_id: String,
        ssh_key: SshPublicKey,
        console_password: Option<PasswordHash>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    DebianPreseed,
    Kickstart,
    ArchinstallPreMounted,
    AlpineInteractive,
    NoCloudSeed,
}

/// These are guest-relative fixed filenames, not caller-controlled host paths.
pub struct AnswerFile {
    pub name: &'static str,
    pub contents: String,
}

impl fmt::Debug for AnswerFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnswerFile")
            .field("name", &self.name)
            .field("contents", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug)]
pub struct RenderedProfile {
    pub delivery: Delivery,
    pub files: Vec<AnswerFile>,
    /// None means this config does not request disk repartitioning.
    pub erase_target: Option<GuestDisk>,
    /// True only when manual installer steps are intrinsic to this profile.
    /// False is NOT a guarantee that installation will complete unattended.
    pub requires_manual_steps: bool,
}

impl Profile {
    pub fn render(&self) -> Result<RenderedProfile> {
        match self {
            Self::Debian {
                identity,
                password,
                target,
            } => {
                let user = &identity.username;
                let host = &identity.hostname;
                let hash = password.as_str();
                let disk = target.0.device();
                let contents = format!(
                    "d-i debian-installer/locale string en_US.UTF-8\n\
                     d-i keyboard-configuration/xkb-keymap select us\n\
                     d-i netcfg/choose_interface select auto\n\
                     d-i netcfg/get_hostname string {host}\n\
                     d-i netcfg/hostname string {host}\n\
                     d-i netcfg/get_domain string local\n\
                     d-i passwd/root-login boolean false\n\
                     d-i passwd/user-fullname string {user}\n\
                     d-i passwd/username string {user}\n\
                     d-i passwd/user-password-crypted password {hash}\n\
                     d-i clock-setup/utc boolean true\n\
                     d-i time/zone string UTC\n\
                     d-i clock-setup/ntp boolean true\n\
                     d-i mirror/country string manual\n\
                     d-i mirror/http/hostname string deb.debian.org\n\
                     d-i mirror/http/directory string /debian\n\
                     d-i mirror/http/proxy string\n\
                     d-i partman-auto/disk string {disk}\n\
                     d-i partman-auto/method string regular\n\
                     d-i partman-auto/choose_recipe select atomic\n\
                     d-i partman-partitioning/confirm_write_new_label boolean true\n\
                     d-i partman/choose_partition select finish\n\
                     d-i partman/confirm boolean true\n\
                     d-i partman/confirm_nooverwrite boolean true\n\
                     d-i apt-setup/cdrom/set-first boolean false\n\
                     d-i apt-setup/use_mirror boolean true\n\
                     tasksel tasksel/first multiselect standard\n\
                     popularity-contest popularity-contest/participate boolean false\n\
                     d-i grub-installer/only_debian boolean true\n\
                     d-i grub-installer/bootdev string {disk}\n\
                     d-i finish-install/reboot_in_progress note\n\
                     d-i debian-installer/exit/poweroff boolean true\n"
                );
                Ok(single(
                    Delivery::DebianPreseed,
                    "preseed.cfg",
                    contents,
                    Some(target.0),
                    false,
                ))
            }
            Self::Kickstart {
                distro: _,
                identity,
                password,
                target,
            } => {
                let user = &identity.username;
                let host = &identity.hostname;
                let hash = password.as_str();
                let disk = target.0.name();
                // No network repository credentials, no shell sections, no clearpart --all
                // without an explicit allowlisted disk. The guest should contain just one disk.
                let contents = format!(
                    "text\n\
                     cdrom\n\
                     lang en_US.UTF-8\n\
                     keyboard us\n\
                     timezone Etc/UTC --utc\n\
                     network --bootproto=dhcp --device=link --activate --hostname={host}\n\
                     rootpw --lock\n\
                     user --name={user} --groups=wheel --password={hash} --iscrypted\n\
                     ignoredisk --only-use={disk}\n\
                     clearpart --all --initlabel --drives={disk}\n\
                     autopart --type=plain\n\
                     bootloader --boot-drive={disk}\n\
                     firstboot --disable\n\
                     poweroff\n\
                     %packages\n\
                     @core\n\
                     %end\n"
                );
                Ok(single(
                    Delivery::Kickstart,
                    "ks.cfg",
                    contents,
                    Some(target.0),
                    false,
                ))
            }
            Self::ArchPreMounted { identity, password } => {
                let config = json!({
                    "hostname": identity.hostname,
                    "disk_config": {
                        "config_type": "pre_mounted_config",
                        "mountpoint": "/mnt/archinstall"
                    },
                    "bootloader": "Grub",
                    "kernels": ["linux"],
                    "timezone": "UTC",
                    "ntp": true
                });
                let credentials = json!({
                    "users": [{
                        "username": identity.username,
                        "enc_password": password.as_str(),
                        "sudo": true
                    }]
                });
                Ok(RenderedProfile {
                    delivery: Delivery::ArchinstallPreMounted,
                    files: vec![
                        AnswerFile {
                            name: "user_configuration.json",
                            contents: config.to_string(),
                        },
                        AnswerFile {
                            name: "user_credentials.json",
                            contents: credentials.to_string(),
                        },
                    ],
                    erase_target: None,
                    requires_manual_steps: true,
                })
            }
            Self::Alpine {
                identity,
                ssh_key,
                target,
            } => {
                let host = &identity.hostname;
                let user = &identity.username;
                let key = &ssh_key.0;
                let disk = target.0.device();
                // setup-alpine sources this as shell. All interpolations are restricted
                // to canonical ASCII tokens or a validated key without any comments.
                // Do NOT pass -e or -q: neither a blank root password nor a skipped disk
                // setup is an acceptable substitute for a completed installation.
                let contents = format!(
                    "KEYMAPOPTS='us us'\n\
                     HOSTNAMEOPTS='{host}'\n\
                     DEVDOPTS='mdev'\n\
                     INTERFACESOPTS='auto lo\n\
                     iface lo inet loopback\n\
                     auto eth0\n\
                     iface eth0 inet dhcp\n\
                     '\n\
                     DNSOPTS='none'\n\
                     TIMEZONEOPTS='UTC'\n\
                     PROXYOPTS='none'\n\
                     APKREPOSOPTS='-1'\n\
                     USEROPTS='-a -u {user}'\n\
                     USERSSHKEY='{key}'\n\
                     SSHDOPTS='openssh'\n\
                     NTPOPTS='chrony'\n\
                     DISKOPTS='-m sys {disk}'\n\
                     LBUOPTS='none'\n\
                     APKCACHEOPTS='none'\n"
                );
                Ok(single(
                    Delivery::AlpineInteractive,
                    "answers",
                    contents,
                    Some(target.0),
                    true,
                ))
            }
            Self::NoCloud {
                identity,
                instance_id,
                ssh_key,
                console_password,
            } => {
                if !(1..=128).contains(&instance_id.len())
                    || !instance_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    return Err(ProvisioningError::InstanceId);
                }
                // JSON objects are also valid YAML documents. A cloud-config header
                // is required. No package installation, disk commands or shell hooks.
                let mut user = json!({
                    "name": identity.username,
                    "lock_passwd": console_password.is_none(),
                    "ssh_authorized_keys": [&ssh_key.0]
                });
                if let Some(password) = console_password {
                    user["hashed_passwd"] = json!(password.as_str());
                }
                let config = json!({
                    "hostname": identity.hostname,
                    "disable_root": true,
                    "ssh_pwauth": false,
                    "users": [user]
                });
                let meta = json!({
                    "instance-id": instance_id,
                    "local-hostname": identity.hostname
                });
                Ok(RenderedProfile {
                    delivery: Delivery::NoCloudSeed,
                    files: vec![
                        AnswerFile {
                            name: "user-data",
                            contents: format!("#cloud-config\n{config}\n"),
                        },
                        AnswerFile {
                            name: "meta-data",
                            contents: format!("{meta}\n"),
                        },
                    ],
                    erase_target: None,
                    requires_manual_steps: false,
                })
            }
        }
    }
}

fn single(
    delivery: Delivery,
    name: &'static str,
    contents: String,
    erase_target: Option<GuestDisk>,
    requires_manual_steps: bool,
) -> RenderedProfile {
    RenderedProfile {
        delivery,
        files: vec![AnswerFile { name, contents }],
        erase_target,
        requires_manual_steps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity::new("nova", "nova-guest").unwrap()
    }

    fn hash() -> PasswordHash {
        PasswordHash::parse(&format!("$6$testsalt${}", "A".repeat(86))).unwrap()
    }

    fn key() -> SshPublicKey {
        // Structurally valid fixture; no private key is embedded.
        let mut wire = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        wire.extend_from_slice(&[42; 32]);
        SshPublicKey::parse(&format!(
            "ssh-ed25519 {} untrusted comment",
            STANDARD.encode(wire)
        ))
        .unwrap()
    }

    #[test]
    fn rejects_plaintext_and_injection() {
        for value in [
            "password",
            "$6$salt$short",
            "!",
            "$6$salt\n$bad",
            "$6$rounds=10$salt$bad",
        ] {
            assert!(PasswordHash::parse(value).is_err());
        }
        assert!(Identity::new("root", "host").is_err());
        assert!(Identity::new("nova\nroot", "host").is_err());
        assert!(Identity::new("nova", "-host").is_err());
        assert!(Identity::new("nova", "host;evil").is_err());
        assert!(SshPublicKey::parse("ssh-ed25519 AAAA").is_err());
        assert!(SshPublicKey::parse(&format!("{}\ncommand", key().0)).is_err());
        assert!(SshPublicKey::parse(&format!("command=\"evil\" {}", key().0)).is_err());
        assert!(!format!("{:?}", hash()).contains("testsalt"));
    }

    #[test]
    fn destructive_profiles_require_explicit_disk_and_use_crypt() {
        let target = EraseGuestDisk(GuestDisk::Virtio);
        let deb = Profile::Debian {
            identity: identity(),
            password: hash(),
            target,
        }
        .render()
        .unwrap();
        assert_eq!(deb.erase_target, Some(GuestDisk::Virtio));
        assert!(
            deb.files[0]
                .contents
                .contains("partman-auto/disk string /dev/vda")
        );
        assert!(
            deb.files[0]
                .contents
                .contains("passwd/user-password-crypted password $6$")
        );
        for distro in [
            KickstartDistro::Fedora,
            KickstartDistro::Rocky,
            KickstartDistro::Alma,
        ] {
            let kick = Profile::Kickstart {
                distro,
                identity: identity(),
                password: hash(),
                target,
            }
            .render()
            .unwrap();
            assert!(kick.files[0].contents.contains("ignoredisk --only-use=vda"));
            assert!(
                kick.files[0]
                    .contents
                    .contains("clearpart --all --initlabel --drives=vda")
            );
            assert!(kick.files[0].contents.contains("--iscrypted"));
            assert!(kick.files[0].contents.contains("rootpw --lock"));
            assert!(!format!("{kick:?}").contains("testsalt"));
        }
    }

    #[test]
    fn arch_and_alpine_are_explicitly_partial() {
        let arch = Profile::ArchPreMounted {
            identity: identity(),
            password: hash(),
        }
        .render()
        .unwrap();
        assert!(arch.requires_manual_steps);
        assert_eq!(arch.erase_target, None);
        let config: serde_json::Value = serde_json::from_str(&arch.files[0].contents).unwrap();
        assert_eq!(config["disk_config"]["config_type"], "pre_mounted_config");
        let creds: serde_json::Value = serde_json::from_str(&arch.files[1].contents).unwrap();
        assert_eq!(creds["users"][0]["enc_password"], hash().as_str());

        let alpine = Profile::Alpine {
            identity: identity(),
            ssh_key: key(),
            target: EraseGuestDisk(GuestDisk::Scsi),
        }
        .render()
        .unwrap();
        assert!(alpine.requires_manual_steps);
        assert!(
            alpine.files[0]
                .contents
                .contains("DISKOPTS='-m sys /dev/sda'")
        );
        assert!(!alpine.files[0].contents.contains("untrusted comment"));
        assert!(!alpine.files[0].contents.contains("empty_root_password"));
    }

    #[test]
    fn nocloud_is_first_boot_only_and_disables_ssh_passwords() {
        for password in [None, Some(hash())] {
            let result = Profile::NoCloud {
                identity: identity(),
                instance_id: "vm-123".into(),
                ssh_key: key(),
                console_password: password.clone(),
            }
            .render()
            .unwrap();
            assert_eq!(result.erase_target, None);
            let config: serde_json::Value = serde_json::from_str(
                result.files[0]
                    .contents
                    .strip_prefix("#cloud-config\n")
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(config["ssh_pwauth"], false);
            assert_eq!(config["users"][0]["lock_passwd"], password.is_none());
            assert_eq!(
                config["users"][0].get("hashed_passwd").is_some(),
                password.is_some()
            );
            let meta: serde_json::Value = serde_json::from_str(&result.files[1].contents).unwrap();
            assert_eq!(meta["instance-id"], "vm-123");
        }
        assert!(
            Profile::NoCloud {
                identity: identity(),
                instance_id: "bad\nid".into(),
                ssh_key: key(),
                console_password: None
            }
            .render()
            .is_err()
        );
    }
}
