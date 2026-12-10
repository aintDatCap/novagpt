//! Workspace, filesystem, command and Git MCP adapters.
use crate::{NovaMcp, reply::tool_reply};
use base64::Engine;
use novagpt_core::{BashRequest, EditRequest, FileWriteRequest, NovaError};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars, tool, tool_router,
};
use serde::Deserialize;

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

#[tool_router(router = workspace_tool_router, vis = "pub(super)")]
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
        self.observed_scoped(
            "open_current_workspace",
            self.workspace_scope(None).as_deref(),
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
        let response = crate::reply::compute(move || state.open_workspace(args.root)).await;
        self.observed_workspace_result("open_workspace", response)
    }

    #[tool(
        description = "Revalidate a known workspace ID or match it against an explicitly supplied allowed canonical root"
    )]
    async fn reconnect_workspace(
        &self,
        Parameters(args): Parameters<ReconnectArgs>,
    ) -> CallToolResult {
        let state = self.workspaces.clone();
        let response = crate::reply::compute(move || {
            state.reconnect_workspace(&args.workspace_id, args.root.as_deref())
        })
        .await;
        self.observed_workspace_result("reconnect_workspace", response)
    }

    #[tool(
        description = "Read bounded root-to-target AGENTS.md instructions; unchanged fingerprints omit instructions"
    )]
    async fn codex_context(
        &self,
        Parameters(args): Parameters<CodexContextArgs>,
    ) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("codex_context", scope, move || {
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
        self.observed_compute("list_workspaces", None, move || state.list_workspaces())
            .await
    }

    #[tool(
        description = "Return the stable canonical workspace ID and root without exposing file content"
    )]
    async fn workspace_snapshot(
        &self,
        Parameters(args): Parameters<WorkspaceArgs>,
    ) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        self.observed_scoped(
            "workspace_snapshot",
            scope.as_deref(),
            tool_reply(self.workspaces.workspace(args.workspace_id.as_deref())),
        )
    }

    #[tool(
        description = "Inspect a bounded, safe file inventory (extensions/manifests/tests, no file contents)"
    )]
    async fn inspect_workspace(&self, Parameters(args): Parameters<InspectArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("inspect_workspace", scope, move || {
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
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("tree", scope, move || {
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
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("grep", scope, move || {
            state.grep(
                args.workspace_id.as_deref(),
                &args.pattern,
                args.max_results.unwrap_or(100),
            )
        })
        .await
    }

    #[tool(
        description = "Search literal text in safe workspace files, respecting .gitignore and .ignore"
    )]
    async fn search(&self, Parameters(args): Parameters<SearchArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("search", scope, move || {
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
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("read", scope, move || {
            state.read_file(args.workspace_id.as_deref(), &args.path)
        })
        .await
    }

    #[tool(
        description = "Read a bounded PNG, JPEG, GIF or WebP from an explicitly guarded workspace path"
    )]
    async fn view_image(&self, Parameters(args): Parameters<FileArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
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
        self.observed_scoped("view_image", scope.as_deref(), reply)
    }

    #[tool(
        description = "Write a workspace text file with optional expected_sha256 conflict detection"
    )]
    async fn write(&self, Parameters(args): Parameters<WriteArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("write", scope, move || {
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
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("edit", scope, move || {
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
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("handoff_to_agent", scope, move || {
            state.create_handoff(args.workspace_id.as_deref(), &args.id, &args.instructions)
        })
        .await
    }

    #[tool(description = "Read a handoff artifact by validated ID from the selected workspace")]
    async fn read_handoff(&self, Parameters(args): Parameters<HandoffReadArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("read_handoff", scope, move || {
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
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let max_secs = args.max_wait_seconds.unwrap_or(20);
        let poll_ms = args.poll_ms.unwrap_or(1000);
        if !(1..=60).contains(&max_secs) || !(250..=5000).contains(&poll_ms) {
            return self.observed_scoped(
                "wait_for_handoff",
                scope.as_deref(),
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
                        return self.observed_scoped(
                            "wait_for_handoff",
                            scope.as_deref(),
                            tool_reply(Ok(status)),
                        );
                    }
                }
                Ok(Err(error)) => {
                    return self.observed_scoped(
                        "wait_for_handoff",
                        scope.as_deref(),
                        tool_reply::<()>(Err(error)),
                    );
                }
                Err(_) => {
                    return self.observed_scoped(
                        "wait_for_handoff",
                        scope.as_deref(),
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
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("export_pro_context", scope, move || {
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
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("load_skill", scope, move || {
            state.load_skill(args.workspace_id.as_deref(), &args.path)
        })
        .await
    }

    #[tool(
        description = "Import a ChatGPT Apps SDK HTTPS attachment into a guarded workspace destination; never download arbitrary hosts"
    )]
    async fn import_file(&self, Parameters(args): Parameters<ImportArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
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
        self.observed_scoped("import_file", scope.as_deref(), response)
    }

    #[tool(
        description = "Apply one guarded unified diff to an existing file; reject stale context and multi-file patches"
    )]
    async fn apply_patch(&self, Parameters(args): Parameters<PatchArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_compute("apply_patch", scope, move || {
            state.apply_unified_patch(args.workspace_id.as_deref(), &args.patch)
        })
        .await
    }

    #[tool(
        description = "Page over recent bounded command output by opaque resource ID, scoped to a workspace (in memory only)"
    )]
    async fn read_output(&self, Parameters(args): Parameters<OutputArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let result = self
            .workspaces
            .workspace(args.workspace_id.as_deref())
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
        self.observed_scoped("read_output", scope.as_deref(), tool_reply(result))
    }

    #[tool(
        description = "Run a host shell command with bounded output and timeout; available without mode flags. Browser tools are independent."
    )]
    async fn bash(&self, Parameters(args): Parameters<BashArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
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
        self.observed_scoped("bash", scope.as_deref(), tool_reply(result))
    }

    #[tool(
        description = "Run bounded, structured Git operations; unsafe or unimplemented write actions fail closed"
    )]
    async fn git(&self, Parameters(args): Parameters<GitArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
        let state = self.workspaces.clone();
        self.observed_scoped(
            "git",
            scope.as_deref(),
            tool_reply(state.git_operation(args.into_request()).await),
        )
    }

    #[tool(description = "Read the workspace Git branch and working tree status")]
    async fn git_status(&self, Parameters(args): Parameters<GitReviewArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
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
        self.observed_scoped("git_status", scope.as_deref(), response)
    }

    #[tool(
        description = "Show Git diff for one guarded path, or workspace stats with include_diff=false"
    )]
    async fn git_diff(&self, Parameters(args): Parameters<GitReviewArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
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
        self.observed_scoped("git_diff", scope.as_deref(), response)
    }

    #[tool(
        description = "Inspect guarded Git changes; raw patch requires path, workspace-wide summary requires include_diff=false"
    )]
    async fn show_changes(&self, Parameters(args): Parameters<GitReviewArgs>) -> CallToolResult {
        let scope = self.workspace_scope(args.workspace_id.as_deref());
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
        self.observed_scoped("show_changes", scope.as_deref(), response)
    }
}

#[cfg(test)]
mod usage_scope_tests {
    use super::*;
    use crate::{NovaExtras, UsageProfiler};
    use novagpt_core::WorkspaceRegistry;

    #[tokio::test]
    async fn actual_workspace_handlers_account_for_canonical_scope_not_transport_identity() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("a.txt"), "default").unwrap();
        std::fs::write(other.path().join("a.txt"), "alternate").unwrap();
        let registry = WorkspaceRegistry::new(home.path(), &[other.path().to_path_buf()]).unwrap();
        let default = registry.default_workspace().workspace_id;
        let alternate = registry.open_workspace(other.path()).unwrap().workspace_id;
        let usage =
            UsageProfiler::persistent(state.path().join("NovaGPT").join("logs").join("fixture"))
                .unwrap();
        let mcp = NovaMcp::with_extras(
            registry,
            NovaExtras {
                usage: usage.clone(),
                ..Default::default()
            },
        );
        let (a, b) = tokio::join!(
            mcp.read(Parameters(FileArgs {
                workspace_id: None,
                path: "a.txt".into()
            })),
            mcp.read(Parameters(FileArgs {
                workspace_id: Some(alternate.clone()),
                path: "a.txt".into()
            }))
        );
        assert_ne!(a.is_error, Some(true));
        assert_ne!(b.is_error, Some(true));
        let denied = mcp
            .read(Parameters(FileArgs {
                workspace_id: Some("not-a-workspace".into()),
                path: "a.txt".into(),
            }))
            .await;
        assert_eq!(denied.is_error, Some(true));
        mcp.server_config();
        let report = usage.report();
        assert_eq!(report.totals.calls, 4);
        assert_eq!(report.by_repository.len(), 2);
        assert_eq!(report.by_repository[&default].calls, 1);
        assert_eq!(report.by_repository[&alternate].calls, 1);
    }
}
