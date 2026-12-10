//! Debug-only supervisor restart control, never compiled into release routing.
use crate::{NovaMcp, reply::tool_reply};
use novagpt_core::{NovaError, NovaResult};
use rmcp::{model::CallToolResult, tool, tool_router};

#[cfg(all(debug_assertions, unix))]
async fn send_dev_restart(path: &std::path::Path) -> NovaResult<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(path)
            .await
            .map_err(|_| NovaError::InvalidInput("Manual-restart supervisor unavailable".into()))?;
        stream
            .write_all(b"restart\n")
            .await
            .map_err(|_| NovaError::InvalidInput("Could not request manual restart".into()))?;
        let mut response = Vec::with_capacity(16);
        let mut reader = tokio::io::BufReader::new(stream.take(16));
        reader
            .read_until(b'\n', &mut response)
            .await
            .map_err(|_| NovaError::InvalidInput("No manual-restart acknowledgement".into()))?;
        match response.as_slice() {
            b"accepted\n" => Ok(serde_json::json!({
                "scheduled": true,
                "message": "Rebuild and graceful restart scheduled by the development supervisor"
            })),
            b"pending\n" => Ok(serde_json::json!({
                "scheduled": false,
                "message": "A manual restart is already scheduled"
            })),
            _ => Err(NovaError::InvalidInput(
                "Invalid manual-restart acknowledgement".into(),
            )),
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), exchange)
        .await
        .map_err(|_| NovaError::InvalidInput("Manual-restart supervisor timed out".into()))?
}

#[cfg(all(debug_assertions, windows))]
async fn send_dev_restart_windows(port: u16, token: &str) -> NovaResult<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(NovaError::InvalidInput(
            "Invalid development restart capability".into(),
        ));
    }
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(|_| NovaError::InvalidInput("Manual-restart supervisor unavailable".into()))?;
        let request = format!("{token} restart\n");
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|_| NovaError::InvalidInput("Could not request manual restart".into()))?;
        let mut response = Vec::with_capacity(16);
        let mut reader = tokio::io::BufReader::new(stream.take(16));
        reader
            .read_until(b'\n', &mut response)
            .await
            .map_err(|_| NovaError::InvalidInput("No manual-restart acknowledgement".into()))?;
        match response.as_slice() {
            b"accepted\n" => Ok(serde_json::json!({
                "scheduled": true,
                "message": "Rebuild and graceful restart scheduled by the development supervisor"
            })),
            b"pending\n" => Ok(serde_json::json!({
                "scheduled": false,
                "message": "A manual restart is already scheduled"
            })),
            _ => Err(NovaError::InvalidInput(
                "Invalid manual-restart acknowledgement".into(),
            )),
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), exchange)
        .await
        .map_err(|_| NovaError::InvalidInput("Manual-restart supervisor timed out".into()))?
}

#[cfg(all(test, debug_assertions, windows))]
mod debug_restart_windows_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn loopback_acknowledgements_are_checked() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("loopback listener");
        let port = listener.local_addr().expect("local address").port();
        let token = "a".repeat(64);
        let token_copy = token.clone();
        let worker = tokio::spawn(async move {
            for response in [b"accepted\n".as_slice(), b"pending\n".as_slice()] {
                let (mut stream, _) = listener.accept().await.expect("connection");
                let mut request = vec![0; 64 + b" restart\n".len()];
                stream.read_exact(&mut request).await.expect("request");
                assert_eq!(request, format!("{token_copy} restart\n").as_bytes());
                stream.write_all(response).await.expect("acknowledgement");
            }
        });
        assert_eq!(
            send_dev_restart_windows(port, &token)
                .await
                .expect("accepted")["scheduled"],
            true
        );
        assert_eq!(
            send_dev_restart_windows(port, &token)
                .await
                .expect("pending")["scheduled"],
            false
        );
        worker.await.expect("server task");
    }

    #[tokio::test]
    async fn invalid_token_and_missing_supervisor_fail_closed() {
        assert!(send_dev_restart_windows(12345, "short").await.is_err());
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("reserve a port");
        let port = listener.local_addr().expect("local address").port();
        drop(listener);
        let result = send_dev_restart_windows(port, &"b".repeat(64)).await;
        assert!(result.is_err(), "unavailable supervisor must fail closed");
    }
}

#[cfg(all(test, debug_assertions, unix))]
mod debug_restart_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn socket_acknowledgements_are_checked() {
        let directory = tempfile::tempdir().expect("fixture");
        let socket_path = directory.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let worker = tokio::spawn(async move {
            for response in [b"accepted\n".as_slice(), b"pending\n".as_slice()] {
                let (mut stream, _) = listener.accept().await.expect("connection");
                let mut command = [0; 8];
                stream.read_exact(&mut command).await.expect("command");
                assert_eq!(&command, b"restart\n");
                stream.write_all(response).await.expect("reply");
            }
        });
        let accepted = send_dev_restart(&socket_path).await.expect("accepted");
        assert_eq!(accepted["scheduled"], true);
        let pending = send_dev_restart(&socket_path).await.expect("pending");
        assert_eq!(pending["scheduled"], false);
        worker.await.expect("server task");
    }

    #[tokio::test]
    async fn missing_supervisor_returns_a_safe_error() {
        let directory = tempfile::tempdir().expect("fixture");
        let error = send_dev_restart(&directory.path().join("missing.sock"))
            .await
            .expect_err("missing control socket must fail");
        assert!(error.to_string().contains("supervisor unavailable"));
    }
}

#[cfg(all(debug_assertions, any(unix, windows)))]
#[tool_router(router = debug_tool_router, vis = "pub(super)")]
impl NovaMcp {
    #[tool(
        description = "Request a manual rebuild and graceful MCP restart from script/dev.py, supported on POSIX and Windows. Source changes never trigger an automatic restart. The current MCP connection may disconnect after acknowledgement."
    )]
    async fn debug_restart(&self) -> CallToolResult {
        #[cfg(unix)]
        let result = match std::env::var_os("NOVAGPT_DEV_RESTART_SOCKET") {
            Some(socket) if std::path::Path::new(&socket).is_absolute() => {
                send_dev_restart(std::path::Path::new(&socket)).await
            }
            _ => Err(NovaError::InvalidInput(
                "Manual restart is unavailable; launch NovaGPT through script/dev.py".into(),
            )),
        };
        #[cfg(windows)]
        let result = match (
            std::env::var("NOVAGPT_DEV_RESTART_PORT")
                .ok()
                .and_then(|value| value.parse::<u16>().ok()),
            std::env::var("NOVAGPT_DEV_RESTART_TOKEN").ok(),
        ) {
            (Some(port), Some(token)) if port > 0 => send_dev_restart_windows(port, &token).await,
            _ => Err(NovaError::InvalidInput(
                "Manual restart is unavailable; launch NovaGPT through script/dev.py".into(),
            )),
        };
        self.observed("debug_restart", tool_reply(result))
    }
}
