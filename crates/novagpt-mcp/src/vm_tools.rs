//! MCP adapters for owned VMs and guest operations.
use crate::{
    IdArgs, NovaMcp,
    reply::{external_reply, tool_reply},
};
use novagpt_core::{NovaError, NovaResult};
use novagpt_vm::VmCreate;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
};
use serde::Deserialize;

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

#[tool_router(router = vm_tool_router, vis = "pub(super)")]
impl NovaMcp {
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
}
