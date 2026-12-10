//! Hyper-V disposable fork lifecycle and redacted PowerShell boundary.
//! Kept independent of ISO installer management and QEMU.
#[cfg(windows)]
use super::windows_hyperv;
use super::{
    MAX_COMMAND_OUTPUT, VmBootProfile, VmError, VmInstance, VmManager, VmResult, VmState, VmStatus,
    run_command, save_instance,
};
use std::{fs, path::Path};
use tokio::time::Duration;

impl VmManager {
    pub(super) async fn hyperv_fork_state(
        &self,
        id: &str,
        action: HypervForkAction,
    ) -> VmResult<VmState> {
        let disk = self.instance_dir(id).join("disk.vhdx");
        let meta = disk.symlink_metadata()?;
        if !meta.is_file() || meta.file_type().is_symlink() || fs::canonicalize(&disk)? != disk {
            return Err(VmError::NotOwned);
        }
        #[cfg(windows)]
        let disk = windows_hyperv::hyperv_path(&disk)?;
        #[cfg(not(windows))]
        let disk = disk.to_str().ok_or(VmError::InvalidData)?.to_owned();
        let script = hyperv_fork_script(id, &disk, action);
        let limit = if action == HypervForkAction::Status {
            15
        } else {
            90
        };
        let answer = powershell(&script, Duration::from_secs(limit)).await?;
        Ok(hyperv_state(&answer))
    }

    pub(super) async fn stop_hyperv_fork(
        &self,
        instance: VmInstance,
        action: HypervForkAction,
    ) -> VmResult<VmStatus> {
        if self.hyperv_fork_state(&instance.id, action).await? != VmState::Stopped {
            return Err(VmError::CommandFailed);
        }
        let stopped = VmInstance {
            state: VmState::Stopped,
            qemu_pid: None,
            qemu_start_ticks: None,
            ..instance
        };
        save_instance(&self.instance_dir(&stopped.id), &stopped)?;
        Ok(VmStatus {
            action: "stop",
            instance: stopped,
        })
    }

    pub(super) async fn start_hyperv_fork(&self, mut instance: VmInstance) -> VmResult<VmStatus> {
        if self
            .hyperv_fork_state(&instance.id, HypervForkAction::Status)
            .await?
            != VmState::Stopped
        {
            return Err(VmError::Busy);
        }
        let dir = self.instance_dir(&instance.id);
        // Reconcile shutdown inside the guest before admission.
        instance.state = VmState::Stopped;
        save_instance(&dir, &instance)?;
        self.check_capacity(instance.cpus, instance.memory_mb, false)?;
        instance.state = VmState::Starting;
        save_instance(&dir, &instance)?;
        let result = self
            .hyperv_fork_state(&instance.id, HypervForkAction::Start)
            .await;
        match result {
            Ok(VmState::Running) => instance.state = VmState::Running,
            other => {
                instance.state = VmState::Failed;
                save_instance(&dir, &instance)?;
                return Err(other.err().unwrap_or(VmError::CommandFailed));
            }
        }
        save_instance(&dir, &instance)?;
        Ok(VmStatus {
            action: "start",
            instance,
        })
    }

    pub(super) async fn destroy_hyperv_fork(&self, id: &str) -> VmResult<()> {
        let name = quote_ps(&hyperv_name(id));
        #[cfg(windows)]
        let disk = quote_ps(&windows_hyperv::hyperv_path(
            &self.instance_dir(id).join("disk.vhdx"),
        )?);
        #[cfg(not(windows))]
        let disk = quote_ps(
            &self
                .instance_dir(id)
                .join("disk.vhdx")
                .display()
                .to_string(),
        );
        // Never authorize destruction using a display name alone. The
        // attached VHDX must match the owned instance's exact disk.
        let script = format!(
            "$ErrorActionPreference = 'Stop'; \
                 $vm = Get-VM -Name {name} -ErrorAction Stop; \
                 $attached = @(Get-VMHardDiskDrive -VM $vm -ErrorAction Stop); \
                 if ($attached.Count -ne 1 -or [IO.Path]::GetFullPath($attached[0].Path) -ine [IO.Path]::GetFullPath({disk})) {{ \
                   throw 'The VM no longer uses its NovaGPT-owned disk' \
                 }}; \
                 if ($vm.State -ne 'Off') {{ Stop-VM -VM $vm -TurnOff -Force -ErrorAction Stop }}; \
                 Remove-VM -VM $vm -Force -ErrorAction Stop"
        );
        powershell(&script, Duration::from_secs(90)).await?;

        Ok(())
    }
}
fn quote_ps(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn hyperv_name(id: &str) -> String {
    format!("NovaGPT-{id}")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HypervForkAction {
    Status,
    Start,
    Stop,
    #[cfg(any(not(unix), test))]
    GracefulStop,
}

fn hyperv_fork_script(id: &str, disk: &str, action: HypervForkAction) -> String {
    let name = quote_ps(&hyperv_name(id));
    let disk = quote_ps(disk);
    let command = match action {
        HypervForkAction::Status => "",
        HypervForkAction::Start => {
            "if ($vm.State -ne 'Off') { throw 'VM is not off' }; Start-VM -VM $vm -ErrorAction Stop | Out-Null;"
        }
        HypervForkAction::Stop => {
            "if ($vm.State -ne 'Off') { Stop-VM -VM $vm -TurnOff -Force -ErrorAction Stop | Out-Null };"
        }
        #[cfg(any(not(unix), test))]
        HypervForkAction::GracefulStop => {
            "if ($vm.State -ne 'Running' -and $vm.State -ne 'Off') { throw 'VM is not running' }; if ($vm.State -eq 'Running') { Stop-VM -VM $vm -Confirm:$false -ErrorAction Stop | Out-Null };"
        }
    };
    format!(
        "$ErrorActionPreference = 'Stop'; \
         $candidates = @(Get-VM -Name {name} -ErrorAction Stop); \
         if ($candidates.Count -ne 1 -or $candidates[0].Name -ine {name}) {{ throw 'VM identity is ambiguous' }}; \
         $vm = $candidates[0]; \
         $attached = @(Get-VMHardDiskDrive -VM $vm -ErrorAction Stop); \
         if ($attached.Count -ne 1 -or [IO.Path]::GetFullPath($attached[0].Path) -ine [IO.Path]::GetFullPath({disk})) {{ \
           throw 'The VM no longer uses its NovaGPT-owned disk' \
         }}; \
         {command} \
         (Get-VM -Id $vm.Id -ErrorAction Stop).State.ToString()"
    )
}

fn hyperv_state(answer: &str) -> VmState {
    match answer.trim() {
        "Running" => VmState::Running,
        "Off" => VmState::Stopped,
        "Starting" => VmState::Starting,
        _ => VmState::Failed,
    }
}

pub(super) async fn start_hyperv(
    id: &str,
    source: &Path,
    overlay: &Path,
    cpus: u8,
    memory: u32,
    boot_profile: VmBootProfile,
) -> VmResult<()> {
    let name = quote_ps(&hyperv_name(id));
    #[cfg(windows)]
    let src = quote_ps(&windows_hyperv::hyperv_path(source)?);
    #[cfg(not(windows))]
    let src = quote_ps(&source.display().to_string());
    #[cfg(windows)]
    let dest = quote_ps(&windows_hyperv::hyperv_path(overlay)?);
    #[cfg(not(windows))]
    let dest = quote_ps(&overlay.display().to_string());
    let mut script = format!(
        "$ErrorActionPreference = 'Stop'; \
         if (Get-VM -Name {name} -ErrorAction SilentlyContinue) {{ throw 'VM already exists' }}; \
         New-VHD -Path {dest} -ParentPath {src} -Differencing -ErrorAction Stop | Out-Null; \
         New-VM -Name {name} -Generation 2 -VHDPath {dest} -MemoryStartupBytes {}MB -ErrorAction Stop | Out-Null; \
         Set-VMProcessor -VMName {name} -Count {cpus} -ErrorAction Stop; \
         Set-VMMemory -VMName {name} -DynamicMemoryEnabled $false -StartupBytes {}MB -ErrorAction Stop; \
         Set-VM -Name {name} -AutomaticStartAction Nothing -AutomaticCheckpointsEnabled $false -ErrorAction Stop; ",
        memory, memory
    );
    match boot_profile {
        VmBootProfile::WindowsUefi => script.push_str(&format!(
            "Set-VMFirmware -VMName {name} -EnableSecureBoot On -SecureBootTemplate 'MicrosoftWindows' -ErrorAction Stop; \
             Set-VMKeyProtector -VMName {name} -NewLocalKeyProtector -ErrorAction Stop; \
             Enable-VMTPM -VMName {name} -ErrorAction Stop; "
        )),
        VmBootProfile::LinuxUefi => script.push_str(&format!(
            "Set-VMFirmware -VMName {name} -EnableSecureBoot Off -ErrorAction Stop; "
        )),
        VmBootProfile::Legacy => {}
    }
    script.push_str(&format!("Start-VM -Name {name} -ErrorAction Stop"));
    powershell(&script, Duration::from_secs(90))
        .await
        .map(|_| ())
}

// PowerShell error records can contain scripts, credentials and host paths.
// Never forward raw messages or arbitrary identifiers; emit fixed labels only.
fn powershell_error_category(stderr: &[u8]) -> &'static str {
    let bounded = &stderr[..stderr.len().min(MAX_COMMAND_OUTPUT)];
    let text = String::from_utf8_lossy(bounded);
    for line in text.lines() {
        let line = line.trim_start();
        let Some(record) = line
            .strip_prefix("+ CategoryInfo")
            .or_else(|| line.strip_prefix("CategoryInfo"))
        else {
            continue;
        };
        let Some((_, detail)) = record.split_once(':') else {
            continue;
        };
        let category = detail.split(':').next().unwrap_or_default().trim();
        match category {
            "PermissionDenied" => return "PermissionDenied",
            "SecurityError" => return "SecurityError",
            "ObjectNotFound" => return "ObjectNotFound",
            "ResourceUnavailable" => return "ResourceUnavailable",
            "ResourceBusy" => return "ResourceBusy",
            "ResourceExists" => return "ResourceExists",
            "InvalidArgument" => return "InvalidArgument",
            "InvalidOperation" => return "InvalidOperation",
            "OperationStopped" => return "OperationStopped",
            "NotInstalled" => return "NotInstalled",
            "NotSpecified" => return "NotSpecified",
            _ => {}
        }
    }
    "Unclassified"
}

fn powershell_failure(exit_code: Option<i32>, stderr: &[u8]) -> VmError {
    VmError::PowerShellFailed {
        exit_code,
        category: powershell_error_category(stderr),
    }
}

pub(super) async fn powershell(script: &str, timeout_duration: Duration) -> VmResult<String> {
    let output = run_command(
        "powershell.exe",
        &[
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script.into(),
        ],
        timeout_duration,
    )
    .await
    .map_err(|error| match error {
        VmError::Io(error) => VmError::PowerShellUnavailable(error.kind()),
        other => other,
    })?;
    if !output.status.success() {
        return Err(powershell_failure(output.status.code(), &output.stderr));
    }
    String::from_utf8(output.stdout).map_err(|_| VmError::InvalidData)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hyperv_fork_actions_require_owned_disk_and_distinguish_shutdown() {
        let disk = r"C:\owned\disk.vhdx";
        for action in [
            HypervForkAction::Status,
            HypervForkAction::Start,
            HypervForkAction::Stop,
            HypervForkAction::GracefulStop,
        ] {
            let script = hyperv_fork_script("vm-0123456789abcdef", disk, action);
            assert!(script.contains("$candidates.Count -ne 1"));
            assert!(script.contains("Get-VMHardDiskDrive -VM $vm"));
            assert!(script.contains("$attached.Count -ne 1"));
            assert!(script.contains(disk));
            assert!(script.contains("Get-VM -Id $vm.Id"));
            if action == HypervForkAction::GracefulStop {
                assert!(script.contains("Stop-VM -VM $vm -Confirm:$false"));
                assert!(!script.contains("-Force"));
                assert!(!script.contains("-TurnOff"));
            }
            if action == HypervForkAction::Stop {
                assert!(script.contains("-TurnOff -Force"));
            }
        }
        assert_eq!(hyperv_state("Running\r\n"), VmState::Running);
        assert_eq!(hyperv_state("Off"), VmState::Stopped);
        assert_eq!(hyperv_state("Starting"), VmState::Starting);
        assert_eq!(hyperv_state("Paused"), VmState::Failed);
        assert_eq!(hyperv_state("Saved"), VmState::Failed);
        assert_eq!(hyperv_state("unexpected"), VmState::Failed);
    }

    #[test]
    fn powershell_failure_reports_only_fixed_category_and_exit_code() {
        let stderr = b"secret-script --password SECRET\n\x1b[31mC:\\private\\disk.vhdx\n    + CategoryInfo : PermissionDenied: (SECRET:String) [], Exception\n    + FullyQualifiedErrorId : SECRET";
        let error = powershell_failure(Some(1), stderr);
        assert!(matches!(
            &error,
            VmError::PowerShellFailed {
                exit_code: Some(1),
                category: "PermissionDenied",
            }
        ));
        for message in [error.to_string(), format!("{error:?}")] {
            assert!(message.contains("PermissionDenied"));
            assert!(message.contains("Some(1)"));
            assert!(!message.contains("SECRET"));
            assert!(!message.contains("secret-script"));
            assert!(!message.contains("private"));
            assert!(!message.contains('\x1b'));
        }
        let unknown = powershell_failure(None, b"+ CategoryInfo : SECRET: arbitrary\xff");
        assert!(matches!(
            unknown,
            VmError::PowerShellFailed {
                exit_code: None,
                category: "Unclassified",
            }
        ));
        let mut oversized = vec![b'x'; MAX_COMMAND_OUTPUT];
        oversized.extend_from_slice(b"\n+ CategoryInfo : SecurityError: hidden");
        assert_eq!(powershell_error_category(&oversized), "Unclassified");
    }
}
