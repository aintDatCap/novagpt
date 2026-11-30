//! Official rmcp-based protocol and transport boundary.
mod audit;
mod output_store;
mod usage;
pub use audit::{AuditEvent, AuditTrail};
use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use base64::Engine;
use novagpt_agents::{AgentManager, AgentRole, SpawnAgent};
use novagpt_browser::{BrowserBridge, ChatGptBrowser};
use novagpt_core::{
    BashRequest, EditRequest, FileWriteRequest, NovaError, NovaResult, WorkspaceRegistry,
};
use novagpt_vm::{VmCreate, VmManager};
pub use output_store::OutputStore;
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_handler, tool_router,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use serde::{Deserialize, Serialize};
use std::{future::Future, net::SocketAddr, sync::Arc};
use subtle::ConstantTimeEq;
pub use usage::UsageProfiler;

#[derive(Clone, Default)]
pub struct NovaExtras {
    pub vm: Option<VmManager>,
    pub agents: Option<AgentManager>,
    /// A dedicated visible browser shared with the subagent backend.
    pub browser: Option<ChatGptBrowser>,
    pub browser_bridge: Option<BrowserBridge>,
    pub output_store: OutputStore,
    pub audit: AuditTrail,
    pub usage: UsageProfiler,
    /// Explicitly approved public tunnel hostname. Never accepts a wildcard.
    pub http_public_hostname: Option<String>,
}

#[derive(Clone)]
pub struct NovaMcp {
    workspaces: WorkspaceRegistry,
    extras: NovaExtras,
}

impl NovaMcp {
    /// The release router contains no reference to the debug-only handler.
    fn configured_tool_router() -> rmcp::handler::server::router::tool::ToolRouter<Self> {
        #[cfg(all(debug_assertions, any(unix, windows)))]
        {
            Self::tool_router() + Self::debug_tool_router()
        }
        #[cfg(not(all(debug_assertions, any(unix, windows))))]
        {
            Self::tool_router()
        }
    }

    pub fn new(workspaces: WorkspaceRegistry) -> Self {
        Self {
            workspaces,
            extras: NovaExtras::default(),
        }
    }
    pub fn with_extras(workspaces: WorkspaceRegistry, extras: NovaExtras) -> Self {
        Self { workspaces, extras }
    }
    fn observed(&self, tool: &'static str, result: CallToolResult) -> CallToolResult {
        let failed = result.is_error.unwrap_or(false);
        self.extras.audit.record(tool, failed);
        if failed
            && let Some(code) = result
                .structured_content
                .as_ref()
                .and_then(|v| v.get("error_code"))
                .and_then(|v| v.as_str())
        {
            self.extras.audit.record_error_code(tool, code);
        }
        if self.extras.usage.enabled() {
            // Only the length is retained; response content never reaches telemetry.
            let chars =
                serde_json::to_string(&result).map_or(0, |serialized| serialized.chars().count());
            let repository_id = self.workspaces.default_workspace().workspace_id;
            self.extras
                .usage
                .observe_tool(tool, chars, failed, &repository_id);
        }
        result
    }

    async fn observed_compute<T, F>(&self, tool: &'static str, job: F) -> CallToolResult
    where
        T: Serialize + Send + 'static,
        F: FnOnce() -> NovaResult<T> + Send + 'static,
    {
        self.observed(tool, compute(job).await)
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct OpenWorkspaceArgs {
    root: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct CodexContextArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    target_path: Option<String>,
    #[serde(default)]
    instruction_fingerprint: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReconnectArgs {
    workspace_id: String,
    #[serde(default)]
    root: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct WorkspaceArgs {
    #[serde(default)]
    workspace_id: Option<String>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct InspectArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    max_entries: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct FileArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TreeArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    max_depth: Option<usize>,
    #[serde(default)]
    max_entries: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SearchArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    query: String,
    #[serde(default)]
    max_results: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct GrepArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    pattern: String,
    #[serde(default)]
    max_results: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct WriteArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    path: String,
    content: String,
    #[serde(default)]
    expected_sha256: Option<String>,
    #[serde(default)]
    create_dirs: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct EditArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    expected_sha256: Option<String>,
    #[serde(default)]
    replace_all: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct HandoffCreateArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    id: String,
    instructions: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ProContextArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    title: String,
    selected_paths: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct HandoffWaitArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    plan_hash: Option<String>,
    #[serde(default)]
    since_iteration: Option<u32>,
    #[serde(default)]
    max_wait_seconds: Option<u64>,
    #[serde(default)]
    poll_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct HandoffReadArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ImportAttachment {
    download_url: String,
    file_id: String,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    file_name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ImportArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    file: ImportAttachment,
    destination: String,
    #[serde(default)]
    overwrite: Option<bool>,
    #[serde(default)]
    expected_sha256: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PatchArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    patch: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct OutputArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    output_resource_id: String,
    #[serde(default)]
    stream: Option<String>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    max_chars: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BashArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    command: String,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct GitArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    action: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    staged: Option<bool>,
    #[serde(default)]
    include_diff: Option<bool>,
    #[serde(default)]
    count: Option<usize>,
    #[serde(default, rename = "ref")]
    reference: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    start_point: Option<String>,
    #[serde(default)]
    create: Option<bool>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    discard_changes: Option<bool>,
    #[serde(default)]
    worktree_id: Option<String>,
    #[serde(default)]
    branch: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct GitReviewArgs {
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    staged: Option<bool>,
    #[serde(default)]
    include_diff: Option<bool>,
}

impl GitArgs {
    fn into_request(self) -> novagpt_core::GitRequest {
        novagpt_core::GitRequest {
            workspace_id: self.workspace_id,
            action: self.action,
            path: self.path,
            staged: self.staged.unwrap_or(false),
            include_diff: self.include_diff.unwrap_or(true),
            count: self.count,
            reference: self.reference,
            name: self.name,
            start_point: self.start_point,
            create: self.create.unwrap_or(false),
            files: self.files,
            message: self.message,
            discard_changes: self.discard_changes.unwrap_or(false),
            worktree_id: self.worktree_id,
            branch: self.branch,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum VmAction {
    Images,
    List,
    Create,
    Status,
    Start,
    Stop,
    EjectIso,
    Destroy,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct VmArgs {
    action: VmAction,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cpus: Option<u8>,
    #[serde(default)]
    memory_mb: Option<u32>,
    /// Approved ISO image name from vm_iso, not a host path.
    #[serde(default)]
    installer_iso: Option<String>,
    /// Up to four NICs: nat, listen:SEGMENT or connect:SEGMENT. No host routing changes.
    #[serde(default)]
    networks: Option<Vec<String>>,
    /// Enable private VNC Unix-socket display within the owned instance.
    #[serde(default)]
    display: Option<bool>,
    /// Enable virtio QEMU Guest Agent channel (guest package installed separately).
    #[serde(default)]
    guest_agent: Option<bool>,
    /// Explicit forced power-off. False requests guest shutdown and fails on timeout.
    #[serde(default)]
    force: Option<bool>,
}

fn vm_linux_options(args: &VmArgs) -> NovaResult<Option<novagpt_vm::linux_qemu::LinuxVmOptions>> {
    if args.networks.is_none() && args.display.is_none() && args.guest_agent.is_none() {
        return Ok(None);
    }
    novagpt_vm::linux_qemu::LinuxVmOptions::from_network_specs(
        args.networks.as_deref(),
        args.display.unwrap_or(false),
        args.guest_agent.unwrap_or(true),
    )
    .map(Some)
    .map_err(|_| NovaError::InvalidInput("Invalid VM network or display options".into()))
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum VmSnapshotAction {
    Create,
    List,
    Restore,
    Delete,
    Promote,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct VmSnapshotArgs {
    action: VmSnapshotAction,
    id: String,
    /// Name of the approved immutable base when promoting a snapshot.
    #[serde(default)]
    image: Option<String>,
    /// Environment checkpoint name (not a test case).
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum VmDesktopInputAction {
    Keys,
    Pointer,
}

// Keep the request schema identical on platforms where QMP input is unsupported.
#[cfg_attr(
    not(unix),
    expect(
        dead_code,
        reason = "Stable MCP schema; QMP desktop input is Unix-only"
    )
)]
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct VmDesktopInputArgs {
    id: String,
    action: VmDesktopInputAction,
    #[serde(default)]
    keys: Option<Vec<String>>,
    /// Absolute tablet coordinate 0..32767.
    #[serde(default)]
    x: Option<u16>,
    #[serde(default)]
    y: Option<u16>,
    #[serde(default)]
    button: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct IdArgs {
    id: String,
}

// Operation-scoped Windows guest authentication: no persistence or audit of
// credential contents. Only the destination VM receives the requested action.
// These request types must remain in the MCP schema on Unix, but their fields
// are read only by the Windows Hyper-V handlers.
#[cfg_attr(
    not(windows),
    expect(dead_code, reason = "Windows-only guest arguments")
)]
#[derive(Deserialize, schemars::JsonSchema)]
struct VmGuestCredentialArgs {
    username: String,
    password: String,
}
#[derive(Deserialize, schemars::JsonSchema)]
struct VmGuestExecArgs {
    id: String,
    #[serde(default)]
    credential: Option<VmGuestCredentialArgs>,
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}
#[derive(Deserialize, schemars::JsonSchema)]
struct VmGuestFileArgs {
    id: String,
    #[serde(default)]
    credential: Option<VmGuestCredentialArgs>,
    guest_path: String,
    #[serde(default)]
    data_base64: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserReadArgs {
    /// Explicit CDP target ID from browser_tabs, not a URL or free-form JavaScript.
    tab_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserNavigateArgs {
    /// Public HTTPS website address; no internal hosts or embedded credentials.
    url: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserViewportArgs {
    /// Viewport width in CSS pixels (320–2560).
    width: u32,
    /// Viewport height in CSS pixels (240–1800).
    height: u32,
    /// Device pixel ratio (1–3, defaults to 1).
    #[serde(default)]
    device_scale_factor: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserElementArgs {
    /// CSS selector for a visible element on the dedicated browsing tab.
    selector: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BrowserTypeArgs {
    /// CSS selector for a visible, non-password editable field.
    selector: String,
    /// Text to insert into the selected field (replaces its current content).
    text: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentSpawnArgs {
    /// An optional human-approved base image; a disposable fork is created for this worker only.
    #[serde(default)]
    vm_image: Option<String>,
    #[serde(default)]
    workspace_id: Option<String>,
    task: String,
    role: String,
    /// Optional display-name hint selected by the parent ChatGPT conversation.
    /// MCP servers cannot read this client-side alias; it is not authorization.
    #[serde(default)]
    connector_name: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    context: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentMessageArgs {
    id: String,
    message: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentResumeArgs {
    id: String,
    manual_check_completed: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentStatusArgs {
    #[serde(default)]
    id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentWaitArgs {
    id: String,
    /// Bounded long-poll: defaults to 20 seconds, maximum 25 seconds.
    #[serde(default)]
    max_wait_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentProgressArgs {
    id: String,
    /// Current worker's private completion credential. Never log it.
    code: String,
    /// One fixed English kind: working, reading, editing, testing, reviewing, blocked.
    kind: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentActivityArgs {
    id: String,
    /// Return only events with a sequence strictly greater than this cursor.
    #[serde(default)]
    after_sequence: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentActivityWaitArgs {
    id: String,
    /// Last sequence seen by the caller; defaults to zero.
    #[serde(default)]
    after_sequence: Option<u64>,
    /// Epoch from the previous snapshot. A different epoch wakes the wait.
    #[serde(default)]
    epoch: Option<u64>,
    /// Defaults to 20 seconds; allowed range 1–25.
    #[serde(default)]
    max_wait_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentFinishedArgs {
    id: String,
    /// Private six-character code from the delegated prompt (never log this).
    code: String,
    /// Untrusted completed report; bounded by the agent manager.
    result: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentPatchArgs {
    id: String,
    /// Private code from the worker's current execution. Never include in logs.
    code: String,
    /// One ordinary Git unified diff for an existing assigned file.
    patch: String,
    /// True checks this callback's availability without touching any file.
    #[serde(default)]
    probe: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentCreateFileArgs {
    id: String,
    /// Private code from the current worker prompt. Never record this code.
    code: String,
    /// New file path within this subagent's allowed real workspace.
    path: String,
    /// Bounded UTF-8 file contents. Existing files are never overwritten.
    content: String,
    /// True checks this callback's availability without touching any file.
    #[serde(default)]
    probe: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct AgentCancelArgs {
    id: String,
    #[serde(default)]
    cleanup_worktree: Option<bool>,
}

fn agent_reply<T: Serialize>(result: novagpt_agents::AgentResult<T>) -> CallToolResult {
    use novagpt_agents::AgentError::*;
    match result {
        Ok(value) => tool_reply(Ok(value)),
        Err(error) => {
            let code = match &error {
                Disabled => "agent_disabled",
                NotFound => "agent_not_found",
                HistoryUnavailable => "agent_history_unavailable",
                ShuttingDown => "agent_shutting_down",
                Capacity => "agent_capacity",
                RecordCapacity => "agent_record_capacity",
                Busy => "agent_busy",
                Cancelled => "agent_cancelled",
                NotWaiting => "agent_not_waiting",
                Invalid | ConnectorMissing => "agent_invalid",
                CompletionDenied => "agent_completion_denied",
                ActivityDenied => "agent_activity_denied",
                PatchDenied => "agent_patch_denied",
                PatchRejected => "agent_patch_rejected",
                CreateRejected => "agent_create_rejected",
                Manual(_) => "agent_manual_action",
                Backend => "agent_backend_unavailable",
                VmUnavailable | VmLeaseEnded => "agent_vm_unavailable",
            };
            error_reply(format!("Invalid input: {error}"), code)
        }
    }
}

fn error_reply(message: String, code: &'static str) -> CallToolResult {
    let mut response = CallToolResult::error(vec![ContentBlock::text(message.clone())]);
    response.structured_content = Some(serde_json::json!({"error": message, "error_code": code}));
    response
}

fn external_reply<T: Serialize, E: std::fmt::Display>(result: Result<T, E>) -> CallToolResult {
    match result {
        Ok(value) => tool_reply(Ok(value)),
        Err(error) => error_reply(format!("Invalid input: {error}"), "external_failure"),
    }
}

fn tool_reply<T: Serialize>(result: NovaResult<T>) -> CallToolResult {
    match result {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value)
                .unwrap_or_else(|_| "{\"error\":\"Unable to serialize response\"}".to_string());
            let mut response = CallToolResult::success(vec![ContentBlock::text(text)]);
            response.structured_content = serde_json::to_value(value).ok();
            response
        }
        Err(err) => {
            let code = match &err {
                NovaError::OutsideAllowedRoot
                | NovaError::BlockedPath
                | NovaError::SymlinkWrite => "workspace_access_denied",
                NovaError::UnknownWorkspace(_) => "workspace_unknown",
                NovaError::StaleWrite => "stale_write",
                NovaError::ReplacementCount(_) => "replacement_count",
                NovaError::InvalidText | NovaError::BinaryFile => "invalid_text",
                NovaError::TooLarge(_) => "limit_exceeded",
                NovaError::InvalidInput(_) => "invalid_input",
                NovaError::StatePoisoned => "state_unavailable",
                NovaError::Io(_) => "filesystem_io",
            };
            error_reply(err.to_string(), code)
        }
    }
}

async fn compute<T, F>(job: F) -> CallToolResult
where
    T: Serialize + Send + 'static,
    F: FnOnce() -> NovaResult<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(job).await {
        Ok(result) => tool_reply(result),
        Err(_) => tool_reply::<()>(Err(NovaError::StatePoisoned)),
    }
}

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

#[tool_router]
impl NovaMcp {
    #[tool(
        description = "Return bounded metadata-only tool, HTTP auth, and response-status diagnostics for this process"
    )]
    async fn runtime_status(&self) -> CallToolResult {
        tool_reply(Ok(self.extras.audit.snapshot_flushed(50).await))
    }

    #[tool(description = "Show safe server capability flags without revealing secrets")]
    fn server_config(&self) -> CallToolResult {
        self.observed(
            "server_config",
            tool_reply(Ok(serde_json::json!({
                "bash_enabled": true,
                "vm_enabled": self.extras.vm.is_some(),
                "subagents_enabled": self.extras.agents.is_some(),
                "dedicated_browser_enabled": self.extras.browser.is_some(),
                "browser_bridge_enabled": self.extras.browser_bridge.is_some(),
                "audit_mode": self.extras.audit.snapshot(1).mode,
                "write_mode": "workspace-guarded",
                "transport_session_is_conversation_identity": false,
                "debug_manual_restart_enabled": cfg!(all(debug_assertions, any(unix, windows)))
                    && (std::env::var_os("NOVAGPT_DEV_RESTART_SOCKET").is_some()
                        || (std::env::var_os("NOVAGPT_DEV_RESTART_PORT").is_some()
                            && std::env::var_os("NOVAGPT_DEV_RESTART_TOKEN").is_some())),
            }))),
        )
    }

    #[tool(
        description = "Open the default, configured workspace without changing any other conversation's selection"
    )]
    fn open_current_workspace(&self) -> CallToolResult {
        self.observed(
            "open_current_workspace",
            tool_reply(Ok(self.workspaces.default_workspace())),
        )
    }

    #[tool(
        description = "Open an allowed canonical workspace. Subsequent tools can use its workspace_id"
    )]
    async fn open_workspace(
        &self,
        Parameters(args): Parameters<OpenWorkspaceArgs>,
    ) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("open_workspace", move || state.open_workspace(args.root))
            .await
    }

    #[tool(
        description = "Revalidate a known workspace ID or match it against an explicitly supplied allowed canonical root"
    )]
    async fn reconnect_workspace(
        &self,
        Parameters(args): Parameters<ReconnectArgs>,
    ) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("reconnect_workspace", move || {
            state.reconnect_workspace(&args.workspace_id, args.root.as_deref())
        })
        .await
    }

    #[tool(
        description = "Read bounded root-to-target AGENTS.md instructions; unchanged fingerprints omit instructions"
    )]
    async fn codex_context(
        &self,
        Parameters(args): Parameters<CodexContextArgs>,
    ) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("codex_context", move || {
            state.codex_instructions(
                args.workspace_id.as_deref(),
                args.target_path.as_deref(),
                args.instruction_fingerprint.as_deref(),
            )
        })
        .await
    }

    #[tool(
        description = "List explicitly opened allowed workspace roots (no implicit active conversation root)"
    )]
    async fn list_workspaces(&self) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("list_workspaces", move || state.list_workspaces())
            .await
    }

    #[tool(
        description = "Return the stable canonical workspace ID and root without exposing file content"
    )]
    async fn workspace_snapshot(
        &self,
        Parameters(args): Parameters<WorkspaceArgs>,
    ) -> CallToolResult {
        self.observed(
            "workspace_snapshot",
            tool_reply(self.workspaces.workspace(args.workspace_id.as_deref())),
        )
    }

    #[tool(
        description = "Inspect a bounded, safe file inventory (extensions/manifests/tests, no file contents)"
    )]
    async fn inspect_workspace(&self, Parameters(args): Parameters<InspectArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("inspect_workspace", move || {
            state.inspect_workspace(
                args.workspace_id.as_deref(),
                args.max_entries.unwrap_or(300),
            )
        })
        .await
    }

    #[tool(
        description = "List safe files and directories within an explicitly selected or default workspace"
    )]
    async fn tree(&self, Parameters(args): Parameters<TreeArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("tree", move || {
            state.tree(
                args.workspace_id.as_deref(),
                args.path.as_deref().unwrap_or("."),
                args.max_depth.unwrap_or(3),
                args.max_entries.unwrap_or(250),
            )
        })
        .await
    }

    #[tool(
        description = "Search safe workspace text files with a ripgrep-style regular expression, respecting .gitignore and .ignore"
    )]
    async fn grep(&self, Parameters(args): Parameters<GrepArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("grep", move || {
            state.grep(
                args.workspace_id.as_deref(),
                &args.pattern,
                args.max_results.unwrap_or(100),
            )
        })
        .await
    }

    #[tool(description = "Search for literal text in safe workspace files")]
    async fn search(&self, Parameters(args): Parameters<SearchArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("search", move || {
            state.search(
                args.workspace_id.as_deref(),
                &args.query,
                args.max_results.unwrap_or(100),
            )
        })
        .await
    }

    #[tool(
        description = "Read a bounded UTF-8 file and return text and SHA-256 for optimistic edits"
    )]
    async fn read(&self, Parameters(args): Parameters<FileArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("read", move || {
            state.read_file(args.workspace_id.as_deref(), &args.path)
        })
        .await
    }

    #[tool(
        description = "Read a bounded PNG, JPEG, GIF or WebP from an explicitly guarded workspace path"
    )]
    async fn view_image(&self, Parameters(args): Parameters<FileArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        let result = tokio::task::spawn_blocking(move || {
            state.view_image(args.workspace_id.as_deref(), &args.path)
        })
        .await;
        let reply = match result {
            Ok(Ok(image)) => {
                let data = base64::engine::general_purpose::STANDARD.encode(&image.bytes);
                let mut answer = CallToolResult::success(vec![ContentBlock::image(
                    data,
                    image.mime_type.to_string(),
                )]);
                answer.structured_content = Some(serde_json::json!({
                    "path": image.path,
                    "mime_type": image.mime_type,
                    "bytes": image.bytes.len()
                }));
                answer
            }
            Ok(Err(error)) => tool_reply::<()>(Err(error)),
            Err(_) => tool_reply::<()>(Err(NovaError::StatePoisoned)),
        };
        self.observed("view_image", reply)
    }

    #[tool(
        description = "Write a workspace text file with optional expected_sha256 conflict detection"
    )]
    async fn write(&self, Parameters(args): Parameters<WriteArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("write", move || {
            state.write_file(FileWriteRequest {
                workspace_id: args.workspace_id.as_deref(),
                path: &args.path,
                content: &args.content,
                expected_sha256: args.expected_sha256.as_deref(),
                create_dirs: args.create_dirs.unwrap_or(true),
            })
        })
        .await
    }

    #[tool(
        description = "Replace one or all exact text matches with optional expected_sha256 conflict detection"
    )]
    async fn edit(&self, Parameters(args): Parameters<EditArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("edit", move || {
            state.edit_file(EditRequest {
                workspace_id: args.workspace_id.as_deref(),
                path: &args.path,
                old_text: &args.old_text,
                new_text: &args.new_text,
                expected_sha256: args.expected_sha256.as_deref(),
                replace_all: args.replace_all.unwrap_or(false),
            })
        })
        .await
    }

    #[tool(
        description = "Create a new bounded handoff plan in the selected workspace; never executes the handoff"
    )]
    async fn handoff_to_agent(
        &self,
        Parameters(args): Parameters<HandoffCreateArgs>,
    ) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("handoff_to_agent", move || {
            state.create_handoff(args.workspace_id.as_deref(), &args.id, &args.instructions)
        })
        .await
    }

    #[tool(description = "Read a handoff artifact by validated ID from the selected workspace")]
    async fn read_handoff(&self, Parameters(args): Parameters<HandoffReadArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("read_handoff", move || {
            state.read_handoff(args.workspace_id.as_deref(), &args.id)
        })
        .await
    }

    #[tool(
        description = "Read-only bounded long-poll for externally produced handoff-run-state.json; does not execute agents"
    )]
    async fn wait_for_handoff(
        &self,
        Parameters(args): Parameters<HandoffWaitArgs>,
    ) -> CallToolResult {
        let max_secs = args.max_wait_seconds.unwrap_or(20);
        let poll_ms = args.poll_ms.unwrap_or(1000);
        if !(1..=60).contains(&max_secs) || !(250..=5000).contains(&poll_ms) {
            return self.observed(
                "wait_for_handoff",
                tool_reply::<()>(Err(NovaError::InvalidInput(
                    "Invalid polling interval or wait duration".into(),
                ))),
            );
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(max_secs);
        loop {
            let state = self.workspaces.clone();
            let id = args.workspace_id.clone();
            let hash = args.plan_hash.clone();
            let iteration = args.since_iteration;
            let result = tokio::task::spawn_blocking(move || {
                state.handoff_status(id.as_deref(), hash.as_deref(), iteration)
            })
            .await;
            match result {
                Ok(Ok(mut status)) => {
                    if status.awaited_terminal || tokio::time::Instant::now() >= deadline {
                        status.next_poll_after_seconds =
                            (!status.awaited_terminal).then_some(poll_ms.div_ceil(1000));
                        return self.observed("wait_for_handoff", tool_reply(Ok(status)));
                    }
                }
                Ok(Err(error)) => {
                    return self.observed("wait_for_handoff", tool_reply::<()>(Err(error)));
                }
                Err(_) => {
                    return self.observed(
                        "wait_for_handoff",
                        tool_reply::<()>(Err(NovaError::StatePoisoned)),
                    );
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(remaining.min(std::time::Duration::from_millis(poll_ms))).await;
        }
    }

    #[tool(
        description = "Export a bounded offline context from explicitly selected workspace files; never overwrites a previous bundle"
    )]
    async fn export_pro_context(
        &self,
        Parameters(args): Parameters<ProContextArgs>,
    ) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("export_pro_context", move || {
            state.export_selected_pro_context(
                args.workspace_id.as_deref(),
                &args.title,
                &args.selected_paths,
            )
        })
        .await
    }

    #[tool(description = "Load a guarded workspace SKILL.md file at an explicit path")]
    async fn load_skill(&self, Parameters(args): Parameters<FileArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("load_skill", move || {
            state.load_skill(args.workspace_id.as_deref(), &args.path)
        })
        .await
    }

    #[tool(
        description = "Import a ChatGPT Apps SDK HTTPS attachment into a guarded workspace destination; never download arbitrary hosts"
    )]
    async fn import_file(&self, Parameters(args): Parameters<ImportArgs>) -> CallToolResult {
        let response = tool_reply(
            self.workspaces
                .import_attachment(novagpt_core::ImportRequest {
                    workspace_id: args.workspace_id,
                    file: novagpt_core::AttachmentRef {
                        download_url: args.file.download_url,
                        file_id: args.file.file_id,
                        mime_type: args.file.mime_type,
                        file_name: args.file.file_name,
                    },
                    destination: args.destination,
                    overwrite: args.overwrite.unwrap_or(false),
                    expected_sha256: args.expected_sha256,
                })
                .await,
        );
        self.observed("import_file", response)
    }

    #[tool(
        description = "Apply one guarded unified diff to an existing file; reject stale context and multi-file patches"
    )]
    async fn apply_patch(&self, Parameters(args): Parameters<PatchArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed_compute("apply_patch", move || {
            state.apply_unified_patch(args.workspace_id.as_deref(), &args.patch)
        })
        .await
    }

    #[tool(
        description = "Page over recent bounded command output by opaque resource ID, scoped to a workspace (in memory only)"
    )]
    async fn read_output(&self, Parameters(args): Parameters<OutputArgs>) -> CallToolResult {
        let result = self
            .workspaces
            .workspace(args.workspace_id.as_deref())
            .map_err(|_| NovaError::InvalidInput("Unknown workspace".into()))
            .and_then(|workspace| {
                self.extras
                    .output_store
                    .read(
                        &workspace.workspace_id,
                        &args.output_resource_id,
                        args.stream.as_deref().unwrap_or("stdout"),
                        args.offset.unwrap_or(0),
                        args.max_chars.unwrap_or(8000),
                    )
                    .map_err(|message| NovaError::InvalidInput(message.into()))
            });
        self.observed("read_output", tool_reply(result))
    }

    #[tool(
        description = "Run a host shell command with bounded output and timeout; available without mode flags. Browser tools are independent."
    )]
    async fn bash(&self, Parameters(args): Parameters<BashArgs>) -> CallToolResult {
        let workspace_id = self
            .workspaces
            .workspace(args.workspace_id.as_deref())
            .map(|workspace| workspace.workspace_id);
        let result = self
            .workspaces
            .run_bash(BashRequest {
                workspace_id: args.workspace_id,
                command: args.command,
                shell: args.shell,
                cwd: args.cwd,
                timeout_ms: args.timeout_ms,
            })
            .await
            .map(|mut value| {
                if let Ok(workspace_id) = workspace_id
                    && let Ok(id) = self.extras.output_store.save(
                        &workspace_id,
                        &value.stdout,
                        &value.stderr,
                        value.truncated,
                    )
                {
                    value.output_resource_id = Some(id);
                }
                value
            });
        self.observed("bash", tool_reply(result))
    }

    #[tool(
        description = "Run bounded, structured Git operations; unsafe or unimplemented write actions fail closed"
    )]
    async fn git(&self, Parameters(args): Parameters<GitArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        self.observed(
            "git",
            tool_reply(state.git_operation(args.into_request()).await),
        )
    }

    #[tool(description = "Read the workspace Git branch and working tree status")]
    async fn git_status(&self, Parameters(args): Parameters<GitReviewArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        let response = tool_reply(
            state
                .git_operation(novagpt_core::GitRequest {
                    workspace_id: args.workspace_id,
                    action: "git_status".into(),
                    path: args.path,
                    ..Default::default()
                })
                .await,
        );
        self.observed("git_status", response)
    }

    #[tool(
        description = "Show Git diff for one guarded path, or workspace stats with include_diff=false"
    )]
    async fn git_diff(&self, Parameters(args): Parameters<GitReviewArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        let response = tool_reply(
            state
                .git_operation(novagpt_core::GitRequest {
                    workspace_id: args.workspace_id,
                    action: "git_diff".into(),
                    path: args.path,
                    staged: args.staged.unwrap_or(false),
                    include_diff: args.include_diff.unwrap_or(true),
                    ..Default::default()
                })
                .await,
        );
        self.observed("git_diff", response)
    }

    #[tool(
        description = "Inspect guarded Git changes; raw patch requires path, workspace-wide summary requires include_diff=false"
    )]
    async fn show_changes(&self, Parameters(args): Parameters<GitReviewArgs>) -> CallToolResult {
        let state = self.workspaces.clone();
        let response = tool_reply(
            state
                .git_operation(novagpt_core::GitRequest {
                    workspace_id: args.workspace_id,
                    action: "show_changes".into(),
                    path: args.path,
                    staged: args.staged.unwrap_or(false),
                    include_diff: args.include_diff.unwrap_or(false),
                    ..Default::default()
                })
                .await,
        );
        self.observed("show_changes", response)
    }

    #[tool(
        description = "List only manually open Chrome tabs at the explicit approved HTTPS origin; bridge must be opt-in at startup"
    )]
    async fn browser_tabs(&self) -> CallToolResult {
        let reply = match &self.extras.browser_bridge {
            Some(bridge) => external_reply(bridge.tabs().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Browser Bridge disabled; enable it explicitly at startup".into(),
            ))),
        };
        self.observed("browser_tabs", reply)
    }

    #[tool(
        description = "Read visible text of a selected approved Chrome tab without navigation or browser input"
    )]
    async fn browser_tab_read(
        &self,
        Parameters(args): Parameters<BrowserReadArgs>,
    ) -> CallToolResult {
        let reply = match &self.extras.browser_bridge {
            Some(bridge) => external_reply(bridge.read_tab(&args.tab_id).await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Browser Bridge disabled; enable it explicitly at startup".into(),
            ))),
        };
        self.observed("browser_tab_read", reply)
    }

    #[tool(
        description = "Launch a visible NovaGPT-owned Chrome window and open its dedicated browsing tab, separate from subagent tabs. Requires ChatGPT Browser enabled at startup."
    )]
    async fn browser_open(&self) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_open().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_open", result)
    }

    #[tool(
        description = "Navigate the dedicated browser tab to public HTTPS or an explicitly specified HTTP(S) loopback URL (localhost, 127.0.0.1, [::1], any port). Call browser_open first; LAN and internal hosts are denied."
    )]
    async fn browser_navigate(
        &self,
        Parameters(args): Parameters<BrowserNavigateArgs>,
    ) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_navigate(&args.url).await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_navigate", result)
    }

    #[tool(
        description = "Read bounded visible page text, title and approved URL (public HTTPS or loopback) from the dedicated Chrome browsing tab. No cookies, passwords, hidden DOM, or arbitrary JavaScript."
    )]
    async fn browser_read(&self) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_read().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_read", result)
    }

    #[tool(
        description = "Capture a real PNG of the dedicated browser tab's visible viewport. Requires an approved public HTTPS or loopback URL and enforces image size limits."
    )]
    async fn browser_screenshot(&self) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => browser.browse_screenshot().await,
            None => {
                return self.observed(
                    "browser_screenshot",
                    tool_reply::<()>(Err(NovaError::InvalidInput(
                        "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
                    ))),
                );
            }
        };
        let reply = match result {
            Ok(screenshot) => {
                let decoded =
                    base64::engine::general_purpose::STANDARD.decode(&screenshot.png_base64);
                match decoded {
                    Ok(bytes)
                        if bytes.len() <= 6 * 1024 * 1024
                            && bytes.starts_with(b"\x89PNG\r\n\x1a\n") =>
                    {
                        let mut response = CallToolResult::success(vec![ContentBlock::image(
                            screenshot.png_base64,
                            "image/png",
                        )]);
                        response.structured_content = Some(serde_json::json!({
                            "url": screenshot.url,
                            "width": screenshot.width,
                            "height": screenshot.height,
                            "mime_type": "image/png",
                            "bytes": bytes.len()
                        }));
                        response
                    }
                    _ => tool_reply::<()>(Err(NovaError::InvalidInput(
                        "Browser screenshot was invalid or too large".into(),
                    ))),
                }
            }
            Err(error) => external_reply::<(), _>(Err(error)),
        };
        self.observed("browser_screenshot", reply)
    }

    #[tool(
        description = "Inspect visible headings, interactive elements, selectors, broken images and horizontal overflow for web development; no arbitrary JavaScript or hidden DOM."
    )]
    async fn browser_inspect(&self) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_inspect().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_inspect", reply)
    }

    #[tool(
        description = "Set a bounded responsive desktop viewport on the dedicated browser tab (width 320–2560, height 240–1800, device_scale_factor 1–3)."
    )]
    async fn browser_viewport(
        &self,
        Parameters(args): Parameters<BrowserViewportArgs>,
    ) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(
                browser
                    .browse_viewport(
                        args.width,
                        args.height,
                        args.device_scale_factor.unwrap_or(1.0),
                    )
                    .await,
            ),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_viewport", reply)
    }

    #[tool(
        description = "Click a visible, unobscured element using a CSS selector and Chrome mouse events. Use only on sites/actions authorized by the user; may submit forms."
    )]
    async fn browser_click(
        &self,
        Parameters(args): Parameters<BrowserElementArgs>,
    ) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_click(&args.selector).await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_click", reply)
    }

    #[tool(
        description = "Replace text in a visible editable CSS-selected field with Chrome input events; password and file fields are forbidden. Authentication stays manual."
    )]
    async fn browser_type(&self, Parameters(args): Parameters<BrowserTypeArgs>) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_type(&args.selector, &args.text).await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_type", reply)
    }

    #[tool(
        description = "Read bounded in-memory JavaScript console messages, exceptions, HTTP error statuses and failed network requests from the dedicated browsing tab. No cookies or request bodies."
    )]
    async fn browser_console(&self) -> CallToolResult {
        let reply = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_console().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_console", reply)
    }

    #[tool(
        description = "Close only NovaGPT's dedicated browsing tab. Does not close the Chrome process or subagent tabs."
    )]
    async fn browser_close(&self) -> CallToolResult {
        let result = match &self.extras.browser {
            Some(browser) => external_reply(browser.browse_close().await),
            None => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Dedicated Chrome disabled; enable ChatGPT Browser at startup".into(),
            ))),
        };
        self.observed("browser_close", result)
    }

    #[tool(
        description = "Manage owned disposable VM forks: images/list/create/status/start/stop/eject_iso/destroy. List returns owned disposable instances and explicitly registered persistent libvirt guests with live state. Images lists persistent guests separately; use their libvirt- UUID IDs with status only. Stop is graceful by default; force=true explicitly kills the disposable guest. Create accepts an optional human-approved installer_iso name, networks=[nat,none,listen:SEGMENT,connect:SEGMENT], up to four NICs; optional private display and guest_agent. Linux QEMU networking never modifies host interfaces. VM support must be enabled in settings or by --vm-home."
    )]
    async fn vm(&self, Parameters(args): Parameters<VmArgs>) -> CallToolResult {
        let response =
            async {
                let Some(vm) = self.extras.vm.clone() else {
                    return external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled));
                };
                let linux_options = match vm_linux_options(&args) {
                    Ok(value) => value,
                    Err(error) => return tool_reply::<()>(Err(error)),
                };
                match args.action {
                    VmAction::Images => external_reply(vm.images()),
                    VmAction::List => external_reply(vm.instances().await.map(
                        |instances| serde_json::json!({"action":"list","instances":instances}),
                    )),
                    VmAction::Create => match args.image {
                        Some(image) => external_reply(
                            vm.create(VmCreate {
                                image,
                                cpus: args.cpus,
                                memory_mb: args.memory_mb,
                                linux_options,
                                installer_iso: args.installer_iso,
                            })
                            .await,
                        ),
                        None => tool_reply::<()>(Err(NovaError::InvalidInput(
                            "image is required for create".into(),
                        ))),
                    },
                    VmAction::Status => match args.id {
                        Some(id) => external_reply(vm.status(&id).await),
                        None => tool_reply::<()>(Err(NovaError::InvalidInput(
                            "id is required for status".into(),
                        ))),
                    },
                    VmAction::Start => match args.id {
                        Some(id) => external_reply(vm.start(&id).await),
                        None => tool_reply::<()>(Err(NovaError::InvalidInput(
                            "id is required for start".into(),
                        ))),
                    },
                    VmAction::Stop => match args.id {
                        Some(id) => {
                            let result = if args.force.unwrap_or(false) {
                                vm.stop(&id).await
                            } else {
                                vm.graceful_stop(&id).await
                            };
                            external_reply(result)
                        }
                        None => tool_reply::<()>(Err(NovaError::InvalidInput(
                            "id is required for stop".into(),
                        ))),
                    },
                    VmAction::EjectIso => match args.id {
                        Some(id) => external_reply(vm.eject_iso(&id).await),
                        None => tool_reply::<()>(Err(NovaError::InvalidInput(
                            "id is required for eject_iso".into(),
                        ))),
                    },
                    VmAction::Destroy => match args.id {
                        Some(id) => external_reply(vm.destroy(&id).await),
                        None => tool_reply::<()>(Err(NovaError::InvalidInput(
                            "id is required for destroy".into(),
                        ))),
                    },
                }
            }
            .await;
        self.observed("vm", response)
    }

    #[tool(
        description = "List approved ISO installation media by name. Import ISO is CLI-only; MCP never accepts an arbitrary host ISO path."
    )]
    fn vm_iso(&self) -> CallToolResult {
        self.observed(
            "vm_iso",
            match &self.extras.vm {
                Some(vm) => external_reply(vm.isos()),
                None => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            },
        )
    }

    #[tool(
        description = "List human-approved immutable NovaGPT VM base images. Import/promote remains local CLI-only; MCP never accepts host image paths."
    )]
    fn vm_image(&self) -> CallToolResult {
        self.observed(
            "vm_image",
            match &self.extras.vm {
                Some(vm) => external_reply(vm.images()),
                None => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            },
        )
    }

    #[tool(
        description = "Offline environment checkpoint of an owned stopped QEMU fork: create/list/restore/delete; legacy BIOS also supports promote to immutable base. Linux UEFI checkpoints include disk and firmware variables and require detached ISO. Hyper-V fork and TPM checkpoints are unsupported."
    )]
    async fn vm_snapshot(&self, Parameters(args): Parameters<VmSnapshotArgs>) -> CallToolResult {
        let response = match &self.extras.vm {
            None => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            Some(vm) => {
                let name = args.name.as_deref().unwrap_or("");
                match args.action {
                    VmSnapshotAction::Create => {
                        external_reply(vm.snapshot_create(&args.id, name).await)
                    }
                    VmSnapshotAction::List => external_reply(vm.snapshot_list(&args.id).await),
                    VmSnapshotAction::Restore => {
                        external_reply(vm.snapshot_restore(&args.id, name).await)
                    }
                    VmSnapshotAction::Delete => {
                        external_reply(vm.snapshot_delete(&args.id, name).await)
                    }
                    VmSnapshotAction::Promote => match args.image.as_deref() {
                        Some(image) => {
                            external_reply(vm.snapshot_promote(&args.id, name, image).await)
                        }
                        None => tool_reply::<()>(Err(NovaError::InvalidInput(
                            "image is required for snapshot promotion".into(),
                        ))),
                    },
                }
            }
        };
        self.observed("vm_snapshot", response)
    }

    #[tool(
        description = "Capture PNG screenshot of the owned running QEMU guest virtual display via private QMP socket. Returns width, height and base64 PNG; cannot see host desktop."
    )]
    async fn vm_desktop_screenshot(&self, Parameters(args): Parameters<IdArgs>) -> CallToolResult {
        #[cfg(unix)]
        let result = match &self.extras.vm {
            Some(vm) => external_reply(vm.desktop_screenshot(&args.id).await),
            None => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
        };
        #[cfg(not(unix))]
        let result = {
            let _ = args;
            external_reply::<(), _>(Err(novagpt_vm::VmError::Unsupported(
                "QMP desktop screenshot requires Unix QEMU",
            )))
        };
        self.observed("vm_desktop_screenshot", result)
    }

    #[tool(
        description = "Send bounded keyboard QCodes or absolute tablet pointer events to an owned running QEMU guest via private QMP. Keys: keys=[ctrl,a]; pointer: x,y in 0..32767 and optional left/right/middle button. Does not control the host desktop."
    )]
    async fn vm_desktop_input(
        &self,
        Parameters(args): Parameters<VmDesktopInputArgs>,
    ) -> CallToolResult {
        #[cfg(unix)]
        let result = match &self.extras.vm {
            None => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            Some(vm) => match args.action {
                VmDesktopInputAction::Keys => external_reply(
                    vm.desktop_keys(&args.id, &args.keys.unwrap_or_default())
                        .await,
                ),
                VmDesktopInputAction::Pointer => match (args.x, args.y) {
                    (Some(x), Some(y)) => external_reply(
                        vm.desktop_pointer(&args.id, x, y, args.button.as_deref())
                            .await,
                    ),
                    _ => tool_reply::<()>(Err(NovaError::InvalidInput(
                        "x and y are required for pointer".into(),
                    ))),
                },
            },
        };
        #[cfg(not(unix))]
        let result = {
            let _ = args;
            external_reply::<(), _>(Err(novagpt_vm::VmError::Unsupported(
                "QMP desktop input requires Unix QEMU",
            )))
        };
        self.observed("vm_desktop_input", result)
    }

    #[tool(
        description = "Check VM guest control availability without reading operation-scoped credentials"
    )]
    async fn vm_guest_status(&self, Parameters(args): Parameters<IdArgs>) -> CallToolResult {
        self.observed(
            "vm_guest_status",
            match &self.extras.vm {
                Some(vm) => external_reply(vm.guest_status_live(&args.id).await),
                None => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            },
        )
    }

    #[tool(
        description = "Execute a bounded program INSIDE an owned QEMU Linux/Windows guest through QEMU Guest Agent (absolute program path, args, timeout_ms); or Hyper-V Windows through PowerShell Direct with an optional operation-scoped credential required there. No host shell execution. QGA timeout may leave guest process running; VM is marked failed until stopped."
    )]
    async fn vm_exec(&self, Parameters(args): Parameters<VmGuestExecArgs>) -> CallToolResult {
        #[cfg(windows)]
        let response = match (&self.extras.vm, args.credential) {
            (Some(vm), Some(credential)) => external_reply(
                vm.exec_windows_fork(
                    &args.id,
                    &novagpt_vm::windows_direct::GuestCredential {
                        username: credential.username,
                        password: credential.password,
                    },
                    &args.program,
                    &args.args,
                    args.timeout_ms.unwrap_or(30_000),
                )
                .await,
            ),
            (None, _) => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            (_, None) => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Hyper-V requires credential".into(),
            ))),
        };
        #[cfg(unix)]
        let response = match &self.extras.vm {
            None => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            Some(vm) if args.credential.is_none() => external_reply(
                vm.exec_qemu_fork(
                    &args.id,
                    &args.program,
                    &args.args,
                    args.timeout_ms.unwrap_or(30_000),
                )
                .await,
            ),
            Some(_) => tool_reply::<()>(Err(NovaError::InvalidInput(
                "QEMU guest agent does not accept a Windows credential".into(),
            ))),
        };
        #[cfg(not(any(windows, unix)))]
        let response = {
            let _ = args;
            external_reply::<(), _>(Err(novagpt_vm::VmError::Unsupported(
                "Guest execution unavailable",
            )))
        };
        self.observed("vm_exec", response)
    }

    #[tool(
        description = "Upload canonical base64 into an owned guest path (never a host path). QEMU Guest Agent on Unix supports 1 MiB transfers in bounded chunks; Windows Hyper-V PowerShell Direct supports 24 KiB with operation-scoped credential."
    )]
    async fn vm_upload(&self, Parameters(args): Parameters<VmGuestFileArgs>) -> CallToolResult {
        #[cfg(windows)]
        let response = match (&self.extras.vm, args.data_base64, args.credential) {
            (Some(vm), Some(data), Some(credential)) => external_reply(
                vm.upload_windows_fork(
                    &args.id,
                    &novagpt_vm::windows_direct::GuestCredential {
                        username: credential.username,
                        password: credential.password,
                    },
                    &args.guest_path,
                    &data,
                )
                .await,
            ),
            (None, _, _) => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            (_, None, _) => {
                tool_reply::<()>(Err(NovaError::InvalidInput("data_base64 required".into())))
            }
            (_, _, None) => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Hyper-V requires credential".into(),
            ))),
        };
        #[cfg(unix)]
        let response = match (&self.extras.vm, args.data_base64) {
            (None, _) => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            (_, None) => {
                tool_reply::<()>(Err(NovaError::InvalidInput("data_base64 required".into())))
            }
            (Some(vm), Some(data)) if args.credential.is_none() => {
                external_reply(vm.upload_qemu_fork(&args.id, &args.guest_path, &data).await)
            }
            (Some(_), Some(_)) => tool_reply::<()>(Err(NovaError::InvalidInput(
                "QEMU guest agent does not accept a Windows credential".into(),
            ))),
        };
        #[cfg(not(any(windows, unix)))]
        let response = {
            let _ = args;
            external_reply::<(), _>(Err(novagpt_vm::VmError::Unsupported(
                "Guest file transfer unavailable",
            )))
        };
        self.observed("vm_upload", response)
    }

    #[tool(
        description = "Download bounded base64 from an owned guest path without creating host files. QEMU Guest Agent Unix supports 1 MiB; Hyper-V PowerShell Direct supports 24 KiB with operation-scoped Windows credentials."
    )]
    async fn vm_download(&self, Parameters(args): Parameters<VmGuestFileArgs>) -> CallToolResult {
        #[cfg(windows)]
        let response = match (&self.extras.vm, args.credential) {
            (Some(vm), Some(credential)) => external_reply(
                vm.download_windows_fork(
                    &args.id,
                    &novagpt_vm::windows_direct::GuestCredential {
                        username: credential.username,
                        password: credential.password,
                    },
                    &args.guest_path,
                )
                .await,
            ),
            (None, _) => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            (_, None) => tool_reply::<()>(Err(NovaError::InvalidInput(
                "Hyper-V requires credential".into(),
            ))),
        };
        #[cfg(unix)]
        let response = match &self.extras.vm {
            None => external_reply::<(), _>(Err(novagpt_vm::VmError::Disabled)),
            Some(vm) if args.credential.is_none() => {
                external_reply(vm.download_qemu_fork(&args.id, &args.guest_path).await)
            }
            Some(_) => tool_reply::<()>(Err(NovaError::InvalidInput(
                "QEMU guest agent does not accept a Windows credential".into(),
            ))),
        };
        #[cfg(not(any(windows, unix)))]
        let response = {
            let _ = args;
            external_reply::<(), _>(Err(novagpt_vm::VmError::Unsupported(
                "Guest file transfer unavailable",
            )))
        };
        self.observed("vm_download", response)
    }

    #[tool(
        description = "Spawn a persistent asynchronous untrusted subagent. vm_image optionally creates a disposable fork from an approved VM base (destroyed on completion/cancel/failure). connector_name is an OPTIONAL parent-selected connected-app display-name hint; omit it if unknown, never guess it from a tool namespace. The initial prompt contains the assignment immediately; there is no separate capability-preflight turn. File edits still require authenticated, credential-bound tool callbacks and verified receipts. If child tools are unavailable, the agent must report NOT APPLIED; no text-only auto-apply."
    )]
    async fn subagent_spawn(&self, Parameters(args): Parameters<AgentSpawnArgs>) -> CallToolResult {
        let response = async {
            let Some(manager) = &self.extras.agents else {
                return agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled));
            };
            let role = match args.role.as_str() {
                "explorer" => AgentRole::Explorer,
                "reviewer" => AgentRole::Reviewer,
                "tester" => AgentRole::Tester,
                "implementer" => AgentRole::Implementer,
                _ => {
                    return tool_reply::<()>(Err(NovaError::InvalidInput(
                        "role must be explorer, reviewer, tester or implementer".into(),
                    )));
                }
            };
            // An optional display-name hint is not authorization. Write callbacks
            // validate the worker credential and assigned paths independently.
            agent_reply(
                manager
                    .spawn_with_connector_vm(
                        SpawnAgent {
                            workspace_id: args.workspace_id,
                            task: args.task,
                            role,
                            paths: args.paths,
                            context: args.context,
                        },
                        args.connector_name.as_deref(),
                        args.vm_image.as_deref(),
                    )
                    .await,
            )
        }
        .await;
        self.observed("subagent_spawn", response)
    }

    #[tool(description = "Send follow-up message to a completed or failed persistent subagent")]
    async fn subagent_message(
        &self,
        Parameters(args): Parameters<AgentMessageArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(manager.message(&args.id, &args.message).await),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_message", response)
    }

    #[tool(
        description = "Resume a waiting subagent after the user confirms manual browser login, verification or focus. Does not bypass verification."
    )]
    async fn subagent_resume(
        &self,
        Parameters(args): Parameters<AgentResumeArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => {
                agent_reply(manager.resume(&args.id, args.manual_check_completed).await)
            }
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_resume", response)
    }

    #[tool(
        description = "List shared server subagent states without identifying ChatGPT conversations as transport sessions"
    )]
    async fn subagent_status(
        &self,
        Parameters(args): Parameters<AgentStatusArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(manager.status(args.id.as_deref()).await),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_status", response)
    }

    #[tool(
        description = "Wait up to 25 seconds for a subagent to complete, fail, be cancelled, or need human action. Returns {agent, timed_out}; timed_out=true means still running. Includes untrusted result on completion. No polling or cancellation."
    )]
    async fn subagent_wait(&self, Parameters(args): Parameters<AgentWaitArgs>) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(
                manager
                    .wait(&args.id, args.max_wait_seconds.unwrap_or(20))
                    .await,
            ),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_wait", response)
    }

    #[tool(
        description = "For a delegated worker only: report an authenticated activity kind while its current execution is running. Requires the current private completion code; no arbitrary details or tool calls are attributed. Accepted kinds: working, reading, editing, testing, reviewing, blocked."
    )]
    async fn subagent_progress(
        &self,
        Parameters(args): Parameters<AgentProgressArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(manager.progress(&args.id, &args.code, &args.kind).await),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_progress", response)
    }

    #[tool(
        description = "Read bounded safe activity metadata for one subagent, optionally after a monotonic sequence cursor. Includes epoch, state and dropped-before cursor; never includes the worker credential."
    )]
    async fn subagent_activity(
        &self,
        Parameters(args): Parameters<AgentActivityArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(
                manager
                    .activity_since(&args.id, args.after_sequence.unwrap_or(0))
                    .await,
            ),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_activity", response)
    }

    #[tool(
        description = "Wait 1–25 seconds for an activity event after a cursor, a changed epoch, or a non-running state. Does not cancel the worker or change subagent_wait lifecycle semantics."
    )]
    async fn subagent_activity_wait(
        &self,
        Parameters(args): Parameters<AgentActivityWaitArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(
                manager
                    .wait_activity(
                        &args.id,
                        args.after_sequence.unwrap_or(0),
                        args.epoch,
                        args.max_wait_seconds.unwrap_or(20),
                    )
                    .await,
            ),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_activity_wait", response)
    }

    #[tool(
        description = "For a delegated subagent only: mark its current task completed using the private six-character code from its prompt. Call once after finishing with id, code, and full result. Code is per execution and is not returned by spawn/status/wait."
    )]
    async fn subagent_finished(
        &self,
        Parameters(args): Parameters<AgentFinishedArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => {
                agent_reply(manager.finished(&args.id, &args.code, &args.result).await)
            }
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_finished", response)
    }

    #[tool(
        description = "For an implementer subagent: apply a guarded one-file Git unified diff to an explicitly assigned existing file, requiring the current private code and returning a verified receipt. Optionally set probe=true with an empty patch to verify this callback without writing a file; the actual assignment is sent immediately. Never claim a real edit from a probe."
    )]
    async fn subagent_apply_patch(
        &self,
        Parameters(args): Parameters<AgentPatchArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) if args.probe => agent_reply(
                manager
                    .probe_tool(&args.id, &args.code, "subagent_apply_patch")
                    .await,
            ),
            Some(manager) => {
                agent_reply(manager.apply_patch(&args.id, &args.code, &args.patch).await)
            }
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_apply_patch", response)
    }

    #[tool(
        description = "For an authenticated implementer subagent: exclusively create a NEW UTF-8 file at a safe path inside its assigned workspace with current private code; never overwrite. Optionally set probe=true with empty path/content to verify this callback without writing a file; the actual assignment is sent immediately. Never claim a real creation from a probe."
    )]
    async fn subagent_create_file(
        &self,
        Parameters(args): Parameters<AgentCreateFileArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) if args.probe => agent_reply(
                manager
                    .probe_tool(&args.id, &args.code, "subagent_create_file")
                    .await,
            ),
            Some(manager) => agent_reply(
                manager
                    .create_file(&args.id, &args.code, &args.path, &args.content)
                    .await,
            ),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_create_file", response)
    }

    #[tool(
        description = "Return bounded untrusted subagent output for independent parent verification"
    )]
    async fn subagent_result(&self, Parameters(args): Parameters<IdArgs>) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(manager.result(&args.id).await),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_result", response)
    }

    #[tool(
        description = "Cancel a subagent without auto-removing worktrees or modifying repository content"
    )]
    async fn subagent_cancel(
        &self,
        Parameters(args): Parameters<AgentCancelArgs>,
    ) -> CallToolResult {
        let response = async {
            if args.cleanup_worktree == Some(true) {
                return tool_reply::<()>(Err(NovaError::InvalidInput(
                    "NovaGPT does not auto-create or remove implementer worktrees yet".into(),
                )));
            }
            match &self.extras.agents {
                Some(manager) => agent_reply(manager.cancel(&args.id).await),
                None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
            }
        }
        .await;
        self.observed("subagent_cancel", response)
    }

    #[tool(
        description = "Read safe bounded diagnostics for the dedicated ChatGPT Browser subagent tab; never reads cookies or challenge tokens"
    )]
    async fn subagent_browser_diagnostics(
        &self,
        Parameters(args): Parameters<IdArgs>,
    ) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(manager.diagnostics(&args.id).await),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed("subagent_browser_diagnostics", response)
    }
}

#[cfg(all(debug_assertions, any(unix, windows)))]
#[tool_router(router = debug_tool_router)]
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

#[tool_handler(
    router = Self::configured_tool_router(),
    name = "novagpt",
    instructions = "Use workspace_id explicitly for non-default roots; these are guarded local coding tools."
)]
impl ServerHandler for NovaMcp {}

pub async fn run_stdio(workspaces: WorkspaceRegistry) -> Result<(), Box<dyn std::error::Error>> {
    run_stdio_with(workspaces, NovaExtras::default()).await
}

pub async fn run_stdio_with(
    workspaces: WorkspaceRegistry,
    extras: NovaExtras,
) -> Result<(), Box<dyn std::error::Error>> {
    let audit = extras.audit.clone();
    let service = NovaMcp::with_extras(workspaces, extras)
        .serve(stdio())
        .await?;
    let outcome = service.waiting().await;
    audit.flush().await;
    outcome?;
    Ok(())
}

/// HTTP audit records only bounded static classifiers, never request URI,
/// headers, identities, secrets, session IDs, bodies or remote IP addresses.
#[derive(Clone)]
struct HttpAuthState {
    token: Arc<String>,
    audit: AuditTrail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthResult {
    Query,
    Bearer,
    Missing,
    InvalidQuery,
    InvalidBearer,
    DuplicateQuery,
    Conflicting,
    QueryTooLong,
}

impl AuthResult {
    fn event(self) -> &'static str {
        match self {
            Self::Query => "http_auth_query_ok",
            Self::Bearer => "http_auth_bearer_ok",
            Self::Missing => "http_auth_missing",
            Self::InvalidQuery => "http_auth_query_invalid",
            Self::InvalidBearer => "http_auth_bearer_invalid",
            Self::DuplicateQuery => "http_auth_query_duplicate",
            Self::Conflicting => "http_auth_conflicting",
            Self::QueryTooLong => "http_auth_query_too_long",
        }
    }
    fn accepted(self) -> bool {
        matches!(self, Self::Query | Self::Bearer)
    }
}

fn authorize_reason(token: &str, request: &Request) -> AuthResult {
    let supplied_header = request.headers().get(AUTHORIZATION);
    let expected = format!("Bearer {token}");
    let header_ok = supplied_header
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.as_bytes().ct_eq(expected.as_bytes()).unwrap_u8() == 1);
    let query = request.uri().query().unwrap_or("");
    if query.len() > 2048 {
        return AuthResult::QueryTooLong;
    }
    let mut query_present = false;
    let mut query_valid = false;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        // Accept the previous query key only to keep existing private connectors
        // working while users transition to novagpt_token. Never advertise it.
        if key == "novagpt_token" || key == "codexpro_token" {
            if query_present {
                return AuthResult::DuplicateQuery;
            }
            query_present = true;
            query_valid = value.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1;
        }
    }
    match (
        supplied_header.is_some(),
        query_present,
        header_ok,
        query_valid,
    ) {
        (true, true, true, true) => AuthResult::Query,
        (true, true, _, _) => AuthResult::Conflicting,
        (false, true, _, true) => AuthResult::Query,
        (false, true, _, false) => AuthResult::InvalidQuery,
        (true, false, true, _) => AuthResult::Bearer,
        (true, false, false, _) => AuthResult::InvalidBearer,
        (false, false, _, _) => AuthResult::Missing,
    }
}

fn response_audit_event(status: StatusCode) -> &'static str {
    match status.as_u16() {
        200 => "http_status_200",
        202 => "http_status_202",
        204 => "http_status_204",
        400 => "http_status_400",
        401 => "http_status_401",
        403 => "http_status_403",
        404 => "http_status_404",
        405 => "http_status_405",
        406 => "http_status_406",
        409 => "http_status_409",
        415 => "http_status_415",
        422 => "http_status_422",
        500 => "http_status_500",
        502 => "http_status_502",
        503 => "http_status_503",
        _ if status.is_success() => "http_status_other_success",
        _ if status.is_client_error() => "http_status_other_client_error",
        _ => "http_status_other_server_error",
    }
}

async fn authorize(
    State(state): State<HttpAuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    let method_event = match *request.method() {
        axum::http::Method::POST => "http_request_post",
        axum::http::Method::GET => "http_request_get",
        axum::http::Method::DELETE => "http_request_delete",
        axum::http::Method::OPTIONS => "http_request_options",
        _ => "http_request_other",
    };
    state.audit.record(method_event, false);
    let decision = authorize_reason(&state.token, &request);
    state.audit.record(decision.event(), !decision.accepted());
    if !decision.accepted() {
        state.audit.record("http_status_401", true);
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    // Strip query credentials before passing the request to the MCP SDK.
    if request.uri().query().is_some() {
        let Ok(safe_uri) = request.uri().path().parse() else {
            state.audit.record("http_status_400", true);
            return (StatusCode::BAD_REQUEST, "Invalid request path").into_response();
        };
        *request.uri_mut() = safe_uri;
    }
    let response = next.run(request).await;
    let status = response.status();
    state
        .audit
        .record(response_audit_event(status), !status.is_success());
    response
}

/// Stop on an interactive interrupt or a supervisor's termination request.
/// A supervisor can now ask the HTTP server to finish active requests and
/// flush its audit before the owning CLI tears down a managed tunnel.
async fn http_shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = term.recv() => {},
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(windows)]
    {
        if let Ok(mut break_event) = tokio::signal::windows::ctrl_break() {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = break_event.recv() => {},
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run_http(
    workspaces: WorkspaceRegistry,
    address: SocketAddr,
    token: String,
) -> Result<(), Box<dyn std::error::Error>> {
    run_http_with(workspaces, address, token, NovaExtras::default()).await
}

pub async fn run_http_with(
    workspaces: WorkspaceRegistry,
    address: SocketAddr,
    token: String,
    extras: NovaExtras,
) -> Result<(), Box<dyn std::error::Error>> {
    if token.len() < 24 {
        return Err("NOVAGPT_HTTP_TOKEN must contain at least 24 characters".into());
    }
    if !address.ip().is_loopback() {
        return Err(
            "HTTP must bind to a loopback address until external security parity is verified"
                .into(),
        );
    }
    let listener = match tokio::net::TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(error) => {
            extras.audit.record("http_bind_failed", true);
            extras.audit.flush().await;
            return Err(error.into());
        }
    };
    run_http_on_listener_with(workspaces, listener, token, extras).await
}

/// Keep the rmcp DNS-rebinding host checks enabled, extending their strict
/// loopback allowlist only for the tunnel hostname explicitly approved locally.
fn http_server_config(
    public_hostname: Option<&str>,
) -> Result<StreamableHttpServerConfig, &'static str> {
    let mut config = StreamableHttpServerConfig::default();
    if let Some(host) = public_hostname {
        let labels: Vec<&str> = host.split('.').collect();
        if host.len() > 253
            || labels.len() < 2
            || labels.iter().any(|label| {
                label.is_empty()
                    || label.len() > 63
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
            })
        {
            return Err("Unsafe public MCP hostname");
        }
        config.allowed_hosts.push(host.to_string());
    }
    Ok(config)
}

/// For managed tunnels, bind *before* starting ngrok: never advertise an
/// endpoint pointed at another process already occupying the configured port.
pub async fn run_http_on_listener_with(
    workspaces: WorkspaceRegistry,
    listener: tokio::net::TcpListener,
    token: String,
    extras: NovaExtras,
) -> Result<(), Box<dyn std::error::Error>> {
    run_http_on_listener_with_shutdown(workspaces, listener, token, extras, http_shutdown_signal())
        .await
}

/// A caller owning startup resources (such as an ngrok child) can register its
/// shutdown signal before spawning them, then hand the same signal to HTTP.
pub async fn run_http_on_listener_with_shutdown<S>(
    workspaces: WorkspaceRegistry,
    listener: tokio::net::TcpListener,
    token: String,
    extras: NovaExtras,
    shutdown: S,
) -> Result<(), Box<dyn std::error::Error>>
where
    S: Future<Output = ()> + Send + 'static,
{
    if token.len() < 24 || !listener.local_addr()?.ip().is_loopback() {
        return Err("MCP HTTP requires a loopback listener and a strong workspace token".into());
    }
    let config = http_server_config(extras.http_public_hostname.as_deref())?;
    let audit = extras.audit.clone();
    let cleanup = extras.clone();
    if extras.http_public_hostname.is_some() {
        audit.record("http_public_host_allowed", false);
    }
    let service = StreamableHttpService::new(
        move || Ok(NovaMcp::with_extras(workspaces.clone(), extras.clone())),
        LocalSessionManager::default().into(),
        config,
    );
    let router = Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(
            HttpAuthState {
                token: Arc::new(token),
                audit: audit.clone(),
            },
            authorize,
        ));
    audit.record("http_server_listening", false);
    let address = listener.local_addr()?;
    tracing::info!(%address, "NovaGPT MCP HTTP listening");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let server = async {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stop_rx.await;
            })
            .await
    };
    tokio::pin!(server);
    tokio::pin!(shutdown);
    let result = tokio::select! {
        result = &mut server => result,
        () = &mut shutdown => {
            audit.record("http_shutdown_requested", false);
            if let Some(manager) = &cleanup.agents { manager.begin_shutdown(); }
            let _ = stop_tx.send(());
            match tokio::time::timeout(std::time::Duration::from_secs(5), &mut server).await {
                Ok(result) => result,
                Err(_) => {
                    audit.record("http_shutdown_drain_timeout", true);
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP drain timed out"))
                }
            }
        }
    };
    if let Some(manager) = cleanup.agents
        && tokio::time::timeout(std::time::Duration::from_secs(12), manager.shutdown())
            .await
            .is_err()
    {
        audit.record("agent_shutdown_timeout", true);
    }
    if let Some(browser) = cleanup.browser
        && tokio::time::timeout(std::time::Duration::from_secs(5), browser.shutdown())
            .await
            .is_err()
    {
        audit.record("browser_shutdown_timeout", true);
    }
    audit.record("http_server_stopped", result.is_err());
    audit.flush().await;
    result?;
    Ok(())
}

#[cfg(test)]
mod error_code_tests {
    use super::*;

    #[test]
    fn agent_capacity_and_callback_denial_are_distinct() {
        for (error, code) in [
            (novagpt_agents::AgentError::Capacity, "agent_capacity"),
            (
                novagpt_agents::AgentError::ActivityDenied,
                "agent_activity_denied",
            ),
            (
                novagpt_agents::AgentError::HistoryUnavailable,
                "agent_history_unavailable",
            ),
        ] {
            let result = agent_reply::<()>(Err(error));
            assert_eq!(result.is_error, Some(true));
            assert_eq!(result.structured_content.unwrap()["error_code"], code);
        }
    }
}
