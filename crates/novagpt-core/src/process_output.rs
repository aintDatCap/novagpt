//! Drain child pipes without unbounded allocations or producer deadlocks.
use tokio::io::{AsyncRead, AsyncReadExt};

pub(crate) async fn read_bounded<R: AsyncRead + Unpin>(
    mut pipe: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut content = Vec::new();
    let mut overflow = false;
    let mut buffer = [0u8; 4096];
    loop {
        let count = pipe.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let remaining = limit.saturating_sub(content.len());
        let kept = count.min(remaining);
        content.extend_from_slice(&buffer[..kept]);
        if count > kept {
            overflow = true;
        }
    }
    Ok((content, overflow))
}

/// A bounded subprocess owns its process group on Unix. Keep the leader
/// unreaped until its pipes are drained: a timeout must not signal a recycled
/// process group ID after the leader has already been reaped.
#[derive(Debug)]
pub(crate) struct Captured {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

#[derive(Debug)]
pub(crate) enum CaptureError {
    Timeout,
    Io(std::io::Error),
}

#[cfg(unix)]
struct ProcessGroup(Option<rustix::process::Pid>);
#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

/// Apply a common capture and cancellation policy to shell and Git children.
/// On Windows a kill-on-close Job Object owns the process tree before the
/// child can execute. Commands that deliberately escape host ownership (for
/// example a guest process started inside WSL) remain outside this contract.
pub(crate) async fn capture(
    mut command: tokio::process::Command,
    timeout: std::time::Duration,
    cap: usize,
) -> Result<Captured, CaptureError> {
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(not(windows))]
    let mut child = command.spawn().map_err(CaptureError::Io)?;
    #[cfg(windows)]
    let mut child = {
        use process_wrap::tokio::{CommandWrap, JobObject, KillOnDrop};
        CommandWrap::from(command)
            .wrap(KillOnDrop)
            .wrap(JobObject)
            .spawn()
            .map_err(CaptureError::Io)?
    };
    #[cfg(unix)]
    let mut group = ProcessGroup(
        child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw),
    );
    let missing = || CaptureError::Io(std::io::Error::other("Child output pipe unavailable"));
    #[cfg(not(windows))]
    let (stdout, stderr) = (
        child.stdout.take().ok_or_else(missing)?,
        child.stderr.take().ok_or_else(missing)?,
    );
    #[cfg(windows)]
    let (stdout, stderr) = (
        child.stdout().take().ok_or_else(missing)?,
        child.stderr().take().ok_or_else(missing)?,
    );
    let result = tokio::time::timeout(timeout, async {
        let ((out, ot), (err, et)) =
            tokio::try_join!(read_bounded(stdout, cap), read_bounded(stderr, cap))?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(Captured {
            status,
            stdout: out,
            stderr: err,
            truncated: ot || et,
        })
    })
    .await;
    match result {
        Ok(Ok(value)) => {
            #[cfg(unix)]
            {
                group.0 = None;
            }
            Ok(value)
        }
        Ok(Err(error)) => {
            #[cfg(unix)]
            drop(group);
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(CaptureError::Io(error))
        }
        Err(_) => {
            #[cfg(unix)]
            drop(group);
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(CaptureError::Timeout)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn bounded_pipe_keeps_prefix_and_drains_remainder() {
        let pipe: &[u8] = b"0123456789";
        let (contents, truncated) = read_bounded(pipe, 4).await.expect("read");
        assert_eq!(contents, b"0123");
        assert!(truncated);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_and_dropped_future_terminate_descendants_holding_pipes() {
        use std::{path::Path, time::Duration};
        async fn wait_ready(path: &Path) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !path.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        for cancel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let survived = dir.path().join("survived");
            let mut command = tokio::process::Command::new("sh");
            command
                .args(["-c", "(touch ready; sleep 2; touch survived) & exit 0"])
                .current_dir(dir.path())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let task = tokio::spawn(capture(
                command,
                Duration::from_secs(if cancel { 20 } else { 1 }),
                64,
            ));
            wait_ready(&ready).await;
            if cancel {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                assert!(matches!(task.await.unwrap(), Err(CaptureError::Timeout)));
            }
            tokio::time::sleep(Duration::from_millis(2200)).await;
            assert!(
                !survived.exists(),
                "descendant survived cancellation/timeout"
            );
        }
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_job_terminates_descendants_when_request_is_cancelled() {
        use std::{process::Stdio, time::Duration};
        let dir = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", r#"$p=Start-Process powershell.exe -ArgumentList '-NoProfile -NonInteractive -Command "Set-Content ready yes; Start-Sleep -Seconds 3; Set-Content survived yes"' -NoNewWindow -PassThru; $p.WaitForExit()"#])
            .current_dir(dir.path()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let task = tokio::spawn(capture(command, Duration::from_secs(30), 1024));
        tokio::time::timeout(Duration::from_secs(15), async {
            while !dir.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child process ready");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!dir.path().join("survived").exists());
    }
}
