//! Build a separate, bootable Ubuntu Server autoinstall ISO using native Linux tools or WSL.
//! Only a trusted ISO explicitly supplied by the local CLI is accepted.
use crate::{VmError, VmResult};
#[cfg(windows)]
use std::io::Write;
use std::{fs, path::Path, process::Stdio};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    time::{Duration, timeout},
};

#[cfg(windows)]
const PREFLIGHT: &str = "import shutil,sys; sys.exit(0 if all(shutil.which(x) for x in ('xorriso','openssl','wslpath')) else 1)";
#[cfg(target_os = "linux")]
const NATIVE_PREFLIGHT: &str = "import shutil,sys; sys.exit(0 if shutil.which('xorriso') else 1)";

// All subprocesses use argv, not a shell. The console password arrives via
// stdin and only its salted SHA-512 crypt hash is written to the remastered ISO.
const REMASTER: &str = r#"
import hashlib, json, os, pathlib, re, subprocess, sys, tempfile

def run(*args, data=None):
    return subprocess.run(args, input=data, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, check=True).stdout

def wslpath(path):
    return run('wslpath', '-a', '-u', path).decode().strip()

def bootable(iso):
    report = run('xorriso', '-indev', iso, '-report_el_torito', 'plain')
    return any(b'UEFI' in line and b'El Torito boot img' in line
               for line in report.splitlines())

def patch_grub(config):
    count = 0
    lines = []
    for line in config.splitlines(keepends=True):
        if re.match(r'^\s*linux(?:efi)?\s+/casper/vmlinuz(?:\s|$)', line):
            if not re.search(r'(?:^|\s)autoinstall(?:\s|$)', line):
                line, n = re.subn(r'(?<!\S)---(?=\s|$)', 'autoinstall ---', line, count=1)
                if n != 1:
                    raise ValueError('unsupported GRUB kernel line')
            count += 1
        lines.append(line)
    if not count:
        raise ValueError('no Ubuntu installer kernel entry')
    patched = ''.join(lines)
    patched = re.sub(r'(?m)^set timeout=\d+$', 'set timeout=3', patched)
    return patched

def main():
    native_hash = sys.argv[4:] == ['--native-hash']
    # Native remastered media contains a sensitive password hash.
    if native_hash:
        os.umask(0o077)
    source, dest = sys.argv[1:3] if native_hash else map(wslpath, sys.argv[1:3])
    username = sys.argv[3]
    password = sys.stdin.buffer.readline().rstrip(b'\r\n')
    if not password or os.path.lexists(dest) or not bootable(source):
        raise ValueError('invalid source or destination')
    with tempfile.TemporaryDirectory(prefix='novagpt-iso-') as tmp:
        tmp = pathlib.Path(tmp)
        def extract(iso, entry, local):
            run('xorriso', '-osirrox', 'on', '-indev', iso,
                '-extract', entry, str(local))
        extract(source, '/.disk/info', tmp/'info')
        info = (tmp/'info').read_text()
        # The top-level autoinstall.yaml format is supported on 24.04+.
        version = re.search(r'Ubuntu-Server\s+(\d+)\.(\d+)', info)
        if not version or tuple(map(int, version.groups())) < (24, 4) or 'amd64' not in info:
            raise ValueError('expected Ubuntu Server 24.04+ amd64')
        extract(source, '/boot/grub/grub.cfg', tmp/'grub-original')
        extract(source, '/md5sum.txt', tmp/'md5-original')
        grub = patch_grub((tmp/'grub-original').read_text())
        (tmp/'grub.cfg').write_text(grub)
        hashed = password.decode('ascii') if native_hash else run('openssl', 'passwd', '-6', '-stdin', data=password+b'\n').decode().strip()
        if not re.fullmatch(r'\$6\$[A-Za-z0-9./]{1,16}\$[A-Za-z0-9./]{86}', hashed):
            raise ValueError('password hashing failed')
        # JSON strings are valid YAML scalars; never interpolate unquoted secrets.
        answer = (
            'autoinstall:\n'
            '  version: 1\n'
            '  locale: en_US.UTF-8\n'
            '  keyboard:\n'
            '    layout: us\n'
            '  refresh-installer:\n'
            '    update: false\n'
            '  identity:\n'
            '    hostname: novagpt-ubuntu\n'
            '    username: '+json.dumps(username)+'\n'
            '    password: '+json.dumps(hashed)+'\n'
            '  ssh:\n'
            '    install-server: false\n'
            '  apt:\n'
            '    geoip: false\n'
            '    fallback: offline-install\n'
            '  storage:\n'
            '    layout:\n'
            '      name: direct\n'
            '  shutdown: poweroff\n'
        )
        (tmp/'autoinstall.yaml').write_text(answer)
        # Keep the media integrity manifest consistent with replaced files.
        checksums = {}
        for line in (tmp/'md5-original').read_text().splitlines():
            match = re.fullmatch(r'([0-9a-fA-F]{32}) [ *](.+)', line)
            if not match:
                raise ValueError('unsupported media checksum format')
            key = match.group(2).removeprefix('./')
            checksums[key] = match.group(1)
        for key, local in [('boot/grub/grub.cfg', 'grub.cfg'),
                           ('autoinstall.yaml', 'autoinstall.yaml')]:
            checksums[key] = hashlib.md5((tmp/local).read_bytes()).hexdigest()
        (tmp/'md5sum.txt').write_text(''.join(f'{value}  ./{key}\n' for key,value in checksums.items()))
        run('xorriso', '-indev', source, '-outdev', dest, '-overwrite', 'on',
            '-map', str(tmp/'grub.cfg'), '/boot/grub/grub.cfg',
            '-map', str(tmp/'autoinstall.yaml'), '/autoinstall.yaml',
            '-map', str(tmp/'md5sum.txt'), '/md5sum.txt',
            '-boot_image', 'any', 'replay', '-commit', '-end')
        if not bootable(dest):
            raise ValueError('UEFI boot entry missing in remastered ISO')
        for entry, local in [('/boot/grub/grub.cfg', 'grub.cfg'),
                             ('/autoinstall.yaml', 'autoinstall.yaml'),
                             ('/md5sum.txt', 'md5sum.txt')]:
            extract(dest, entry, tmp/(local+'.verify'))
            if (tmp/(local+'.verify')).read_bytes() != (tmp/local).read_bytes():
                raise ValueError('remastered file verification failed')

if __name__ == '__main__':
    try:
        if sys.argv[1:] == ['--self-test']:
            assert patch_grub('  linux /casper/vmlinuz quiet ---\n') == '  linux /casper/vmlinuz quiet autoinstall ---\n'
            assert patch_grub('linux /casper/vmlinuz autoinstall ---\n') == 'linux /casper/vmlinuz autoinstall ---\n'
            for bad in ['set timeout=3\n', 'linux /casper/vmlinuz quiet\n']:
                try:
                    patch_grub(bad)
                except ValueError:
                    continue
                raise AssertionError('unsupported config accepted')
        else:
            main()
    except Exception:
        # Never emit subprocess output, arguments, or password/hash contents.
        sys.exit(1)
"#;

fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && name != "root"
}

#[cfg(windows)]
fn console_password() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

async fn private_command(
    program: &str,
    args: &[&str],
    input: &[u8],
    limit: Duration,
) -> VmResult<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or(VmError::CommandFailed)?;
    stdin.write_all(input).await?;
    drop(stdin);
    let output = timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| VmError::Timeout)??;
    if !output.status.success() {
        return Err(VmError::CommandFailed);
    }
    if output.stdout.len() > 8192 {
        return Err(VmError::OutputLimit);
    }
    Ok(output.stdout)
}

#[cfg(windows)]
pub(super) async fn preflight(username: &str) -> VmResult<()> {
    if !valid_username(username) {
        return Err(VmError::InvalidData);
    }
    private_command("wsl.exe", &["--exec", "python3", "-c", PREFLIGHT], b"", Duration::from_secs(30))
        .await.map_err(|_| VmError::Unsupported("Ubuntu unattended install requires WSL default distribution with python3, xorriso and openssl"))?;
    Ok(())
}

#[cfg(windows)]
pub(super) async fn prepare(
    source: &Path,
    home: &Path,
    username: &str,
) -> VmResult<std::path::PathBuf> {
    let password = console_password();
    let input = format!("{password}\n");
    // Windows DPAPI (current local account); never put a plaintext credential
    // in the arguments, manifest, ISO, process output, or command logs.
    let encrypted = private_command("powershell.exe", &[
        "-NoProfile", "-NonInteractive", "-Command",
        "$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.Security; $p=[Console]::ReadLine(); $b=[Text.Encoding]::UTF8.GetBytes($p); [Convert]::ToBase64String([System.Security.Cryptography.ProtectedData]::Protect($b,$null,[System.Security.Cryptography.DataProtectionScope]::CurrentUser))"
    ], input.as_bytes(), Duration::from_secs(30)).await
        .map_err(|_| VmError::Unsupported("Ubuntu console credential could not be protected with Windows DPAPI"))?;
    let cipher = std::str::from_utf8(&encrypted)
        .map_err(|_| VmError::InvalidData)?
        .trim();
    if cipher.len() < 64
        || !cipher
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err(VmError::InvalidData);
    }
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(home.join("ubuntu-console.dpapi"))?;
    file.write_all(cipher.as_bytes())?;
    file.sync_all()?;

    let destination = home.join("ubuntu-autoinstall.iso");
    let source_arg = super::hyperv_path(source)?;
    let dest_arg = super::hyperv_path(&destination)?;
    private_command("wsl.exe", &["--exec", "python3", "-c", REMASTER, &source_arg, &dest_arg, username],
        input.as_bytes(), Duration::from_secs(1800)).await
        .map_err(|error| match error {
            VmError::Timeout => VmError::Timeout,
            _ => VmError::Unsupported("Ubuntu ISO remaster failed; expected trusted Ubuntu Server 24.04+ amd64 media with GRUB, UEFI and checksums; inspect WSL tools and available disk space"),
        })?;
    if !destination.is_file() || fs::metadata(&destination)?.len() == 0 {
        return Err(VmError::InvalidData);
    }
    Ok(destination)
}

/// Native Linux preflight. Does not invoke WSL or require a plaintext password.
#[cfg(target_os = "linux")]
pub(crate) async fn preflight_native(username: &str) -> VmResult<()> {
    if !valid_username(username) {
        return Err(VmError::InvalidData);
    }
    private_command(
        "python3",
        &["-c", NATIVE_PREFLIGHT],
        b"",
        Duration::from_secs(30),
    )
    .await
    .map_err(|_| {
        VmError::Unsupported("Ubuntu unattended install requires native python3 and xorriso")
    })?;
    Ok(())
}

/// Remaster trusted Ubuntu media without WSL. The caller must pass a private,
/// owned installer directory and a previously validated console password hash.
/// This does not start a VM, store a plaintext password, or verify guest installation.
#[cfg(target_os = "linux")]
pub(crate) async fn prepare_native(
    source: &Path,
    home: &Path,
    username: &str,
    password: &crate::provisioning::PasswordHash,
) -> VmResult<std::path::PathBuf> {
    preflight_native(username).await?;
    let source = fs::canonicalize(source)?;
    let home = fs::canonicalize(home)?;
    if !source.is_file() || !home.is_dir() {
        return Err(VmError::InvalidData);
    }
    let destination = home.join("ubuntu-autoinstall.iso");
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(VmError::InvalidData);
    }
    let source_arg = source.to_str().ok_or(VmError::InvalidData)?;
    let dest_arg = destination.to_str().ok_or(VmError::InvalidData)?;
    let input = format!("{}\n", password.as_str());
    private_command(
        "python3",
        &["-c", REMASTER, source_arg, dest_arg, username, "--native-hash"],
        input.as_bytes(),
        Duration::from_secs(1800),
    )
    .await
    .map_err(|error| match error {
        VmError::Timeout => VmError::Timeout,
        _ => VmError::Unsupported("Native Ubuntu ISO remaster failed; expected trusted Ubuntu Server 24.04+ amd64 media with GRUB, UEFI and checksums"),
    })?;
    if !destination.is_file() || fs::metadata(&destination)?.len() == 0 {
        return Err(VmError::InvalidData);
    }
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn username_validation_is_strict() {
        assert!(valid_username("nova"));
        assert!(valid_username("nova_1"));
        for name in ["", "root", "UPPER", "-nova", "bad name", "bad\nname"] {
            assert!(!valid_username(name));
        }
    }

    #[cfg(windows)]
    #[test]
    fn password_is_high_entropy_and_command_safe() {
        let a = console_password();
        let b = console_password();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    // Opt-in: only exercises pure GRUB transformations, never creates a VM.
    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires WSL Python"]
    async fn grub_kernel_patch() {
        private_command(
            "wsl.exe",
            &["--exec", "python3", "-c", REMASTER, "--self-test"],
            b"",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    }
    // Native pure transformation smoke test; no media or VM resources touched.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn native_grub_kernel_patch() {
        private_command(
            "python3",
            &["-c", REMASTER, "--self-test"],
            b"",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    }

    // Real media smoke test; creates only a temporary ISO and encrypted credential.
    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires WSL tools, explicit trusted source ISO and temporary storage"]
    async fn remaster_real_ubuntu_iso() {
        let source = std::env::var_os("NOVAGPT_TEST_UBUNTU_ISO").expect("explicit test ISO");
        let storage =
            std::env::var_os("NOVAGPT_TEST_UBUNTU_TMP").expect("explicit temporary directory");
        let source = fs::canonicalize(source).unwrap();
        let temp = tempfile::tempdir_in(storage).unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        preflight("nova").await.unwrap();
        let dest = prepare(&source, &home, "nova").await.unwrap();
        assert_ne!(source, dest);
        assert!(fs::metadata(&dest).unwrap().len() > 1024 * 1024);
        assert!(home.join("ubuntu-console.dpapi").is_file());
    }
}
