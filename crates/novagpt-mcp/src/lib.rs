//! Official rmcp-based protocol and transport boundary.
mod audit;
mod output_store;
mod usage;
pub use audit::{AuditEvent, AuditTrail};
mod agent_tools;
mod browser_tools;
#[cfg(all(debug_assertions, any(unix, windows)))]
mod debug_restart;
mod reply;
mod transport;
mod vm_tools;
mod workspace_tools;

use novagpt_agents::AgentManager;
use novagpt_browser::{BrowserBridge, ChatGptBrowser};
use novagpt_core::{NovaResult, WorkspaceRegistry};
use novagpt_vm::VmManager;
pub use output_store::OutputStore;
use reply::compute;
use rmcp::{ServerHandler, model::CallToolResult, schemars, tool_handler};
use serde::{Deserialize, Serialize};
pub use transport::{
    run_http, run_http_on_listener_with, run_http_on_listener_with_shutdown, run_http_with,
    run_stdio, run_stdio_with,
};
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
    /// Compose capability routers; no parallel registry or dispatch table.
    fn tool_router() -> rmcp::handler::server::router::tool::ToolRouter<Self> {
        Self::workspace_tool_router()
            + Self::browser_tool_router()
            + Self::vm_tool_router()
            + Self::agent_tool_router()
    }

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
        self.observed_scoped(tool, None, result)
    }

    fn workspace_scope(&self, id: Option<&str>) -> Option<String> {
        if !self.extras.usage.enabled() {
            return None;
        }
        self.workspaces
            .workspace(id)
            .ok()
            .map(|workspace| workspace.workspace_id)
    }

    // Only typed workspace-opening and agent-spawn handlers use this; never infer scope
    // from arbitrary tool output or caller-provided identifiers.
    fn observed_workspace_result(
        &self,
        tool: &'static str,
        result: CallToolResult,
    ) -> CallToolResult {
        let scope = result
            .structured_content
            .as_ref()
            .and_then(|v| v.get("workspace_id"))
            .and_then(|v| v.as_str())
            .and_then(|id| self.workspace_scope(Some(id)));
        self.observed_scoped(tool, scope.as_deref(), result)
    }

    fn observed_scoped(
        &self,
        tool: &'static str,
        repository_id: Option<&str>,
        result: CallToolResult,
    ) -> CallToolResult {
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
            self.extras
                .usage
                .observe_tool(tool, chars, failed, repository_id);
        }
        result
    }

    async fn observed_compute<T, F>(
        &self,
        tool: &'static str,
        repository_id: Option<String>,
        job: F,
    ) -> CallToolResult
    where
        T: Serialize + Send + 'static,
        F: FnOnce() -> NovaResult<T> + Send + 'static,
    {
        self.observed_scoped(tool, repository_id.as_deref(), compute(job).await)
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct IdArgs {
    id: String,
}

#[tool_handler(
    router = Self::configured_tool_router(),
    name = "novagpt",
    instructions = "Use workspace_id explicitly for non-default roots; these are guarded local coding tools."
)]
impl ServerHandler for NovaMcp {}
