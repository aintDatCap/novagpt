//! MCP adapters for delegated worker lifecycle and authenticated callbacks.
use crate::{
    IdArgs, NovaMcp,
    reply::{agent_reply, tool_reply},
};
use novagpt_agents::{AgentRole, SpawnAgent};
use novagpt_core::NovaError;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
};
use serde::Deserialize;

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

#[tool_router(router = agent_tool_router, vis = "pub(super)")]
impl NovaMcp {
    #[tool(
        description = "Spawn a persistent asynchronous untrusted subagent. Ordinary assignments may be queued when active capacity is full; inspect state or wait. vm_image optionally creates a disposable fork from an approved VM base (destroyed on completion/cancel/failure). connector_name is an OPTIONAL parent-selected connected-app display-name hint; omit it if unknown, never guess it from a tool namespace. The initial prompt contains the assignment immediately; there is no separate capability-preflight turn. File edits still require authenticated, credential-bound tool callbacks and verified receipts. If child tools are unavailable, the agent must report NOT APPLIED; no text-only auto-apply."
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
        self.observed_workspace_result("subagent_spawn", response)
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
        self.observed_agent("subagent_message", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_resume", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_status", args.id.as_deref(), response)
            .await
    }

    #[tool(
        description = "Wait up to 25 seconds for a subagent to complete, fail, be cancelled, or need human action. Returns {agent, timed_out}; timed_out=true means still queued or running. Includes untrusted result on completion. No polling or cancellation."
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
        self.observed_agent("subagent_wait", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_progress", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_activity", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_activity_wait", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_finished", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_apply_patch", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_create_file", Some(&args.id), response)
            .await
    }

    #[tool(
        description = "Return bounded untrusted subagent output for independent parent verification"
    )]
    async fn subagent_result(&self, Parameters(args): Parameters<IdArgs>) -> CallToolResult {
        let response = match &self.extras.agents {
            Some(manager) => agent_reply(manager.result(&args.id).await),
            None => agent_reply::<()>(Err(novagpt_agents::AgentError::Disabled)),
        };
        self.observed_agent("subagent_result", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_cancel", Some(&args.id), response)
            .await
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
        self.observed_agent("subagent_browser_diagnostics", Some(&args.id), response)
            .await
    }
}

impl NovaMcp {
    async fn observed_agent(
        &self,
        tool: &'static str,
        id: Option<&str>,
        response: CallToolResult,
    ) -> CallToolResult {
        // Do not attribute rejected callbacks to the target repository.
        let scope = if self.extras.usage.enabled() && !response.is_error.unwrap_or(false) {
            match (&self.extras.agents, id) {
                (Some(manager), Some(id)) => manager.workspace_id(id).await,
                _ => None,
            }
        } else {
            None
        };
        self.observed_scoped(tool, scope.as_deref(), response)
    }
}
