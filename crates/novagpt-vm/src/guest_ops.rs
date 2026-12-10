//! Live guest and desktop operations against explicitly owned QEMU endpoints.
#[cfg(unix)]
use super::{VmBackend, VmError, VmExecResult, VmState, qga, qmp, save_instance};
use super::{VmGuestStatus, VmManager, VmResult};
#[cfg(unix)]
use std::{fs, path::PathBuf};
#[cfg(unix)]
use uuid::Uuid;

impl VmManager {
    #[cfg(unix)]
    pub(super) async fn owned_qemu_socket(&self, id: &str, name: &str) -> VmResult<PathBuf> {
        let instance = self.load_instance(id)?;
        if instance.backend != VmBackend::Qemu || instance.state != VmState::Running {
            return Err(VmError::Unsupported(
                "QEMU guest is not in a managed running state",
            ));
        }
        let locally_owned = {
            let mut children = self.inner.children.lock().await;
            match children.get_mut(id) {
                Some(child) => child.try_wait()?.is_none(),
                None => false,
            }
        };
        if !locally_owned && !self.verified_orphan(&instance).await? {
            return Err(VmError::NotOwned);
        }
        let dir = self.instance_dir(id);
        if fs::canonicalize(&dir)? != dir {
            return Err(VmError::NotOwned);
        }
        if !matches!(name, "qga.sock" | "qmp.sock") {
            return Err(VmError::InvalidData);
        }
        let socket = dir.join(name);
        use std::os::unix::fs::FileTypeExt;
        if !socket
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            return Err(VmError::Unsupported("QEMU Guest Agent socket unavailable"));
        }
        Ok(socket)
    }

    #[cfg(unix)]
    async fn owned_qga_socket(&self, id: &str) -> VmResult<PathBuf> {
        self.owned_qemu_socket(id, "qga.sock").await
    }

    #[cfg(unix)]
    pub async fn desktop_screenshot(&self, id: &str) -> VmResult<qmp::VmScreenshot> {
        let socket = self.owned_qemu_socket(id, "qmp.sock").await?;
        let frame = self
            .instance_dir(id)
            .join(format!("screen-{}.png", Uuid::new_v4().simple()));
        let result = qmp::screenshot(id, &socket, &frame).await;
        if frame
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
        {
            let _ = fs::remove_file(frame);
        }
        result
    }

    #[cfg(unix)]
    pub async fn desktop_keys(&self, id: &str, keys: &[String]) -> VmResult<qmp::VmDesktopAction> {
        let socket = self.owned_qemu_socket(id, "qmp.sock").await?;
        qmp::keys(id, &socket, keys).await
    }

    #[cfg(unix)]
    pub async fn desktop_pointer(
        &self,
        id: &str,
        x: u16,
        y: u16,
        button: Option<&str>,
    ) -> VmResult<qmp::VmDesktopAction> {
        let socket = self.owned_qemu_socket(id, "qmp.sock").await?;
        qmp::pointer(id, &socket, x, y, button).await
    }

    /// Health is proven with guest-ping, not inferred from a guest-agent socket.
    pub async fn guest_status_live(&self, id: &str) -> VmResult<VmGuestStatus> {
        #[cfg(unix)]
        if self.backend() == VmBackend::Qemu {
            let result = match self.owned_qga_socket(id).await {
                Ok(socket) => qga::ping(&socket).await.is_ok(),
                Err(VmError::NotFound | VmError::InvalidName) => return Err(VmError::NotFound),
                Err(_) => false,
            };
            return Ok(VmGuestStatus {
                action: "guest_status",
                id: id.to_owned(),
                available: result,
                reason: if result {
                    "QEMU Guest Agent responded to guest-ping"
                } else {
                    "Guest Agent unavailable; install and start qemu-guest-agent inside the VM"
                }
                .to_owned(),
            });
        }
        self.guest_status(id)
    }

    #[cfg(unix)]
    pub async fn exec_qemu_fork(
        &self,
        id: &str,
        program: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> VmResult<VmExecResult> {
        let valid_windows = program.len() > 3
            && program.as_bytes()[0].is_ascii_alphabetic()
            && program.as_bytes()[1] == b':'
            && program.as_bytes()[2] == b'\\';
        if !program.starts_with('/') && !valid_windows {
            return Err(VmError::InvalidData);
        }
        let mut argv = vec![program.to_owned()];
        argv.extend_from_slice(args);
        Self::validate_exec(Some(&argv), None, None, Some(timeout_ms))?;
        let socket = self.owned_qga_socket(id).await?;
        let result = qga::exec(id, &socket, program, args, timeout_ms).await;
        if matches!(result, Err(VmError::Timeout)) {
            // QGA guest-exec cannot be cancelled. Fail closed until explicitly
            // stopped and inspected; no second command is issued unknowingly.
            let mut record = self.load_instance(id)?;
            record.state = VmState::Failed;
            save_instance(&self.instance_dir(id), &record)?;
        }
        result
    }

    #[cfg(unix)]
    pub async fn upload_qemu_fork(
        &self,
        id: &str,
        guest_path: &str,
        data_base64: &str,
    ) -> VmResult<serde_json::Value> {
        let socket = self.owned_qga_socket(id).await?;
        qga::upload(id, &socket, guest_path, data_base64).await
    }

    #[cfg(unix)]
    pub async fn download_qemu_fork(
        &self,
        id: &str,
        guest_path: &str,
    ) -> VmResult<serde_json::Value> {
        let socket = self.owned_qga_socket(id).await?;
        qga::download(id, &socket, guest_path).await
    }
}
