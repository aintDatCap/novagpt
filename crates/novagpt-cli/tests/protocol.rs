use serde_json::{Value, json};

#[test]
fn explicitly_enabled_vm_inventory_is_reachable_over_real_mcp_stdio() {
    let workspace = tempfile::tempdir().expect("fixture");
    let vm_home = tempfile::tempdir().expect("VM home");
    let private = tempfile::tempdir().expect("isolated state");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_novagpt"))
        .arg("--root")
        .arg(workspace.path())
        .arg("--vm-home")
        .arg(vm_home.path())
        .env(
            if cfg!(windows) {
                "LOCALAPPDATA"
            } else {
                "XDG_STATE_HOME"
            },
            private.path(),
        )
        .arg("stdio")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start");
    {
        let mut input = child.stdin.take().expect("stdin");
        for message in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"nova-vm-test","version":"0.0.1"}
            }}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":"vm","arguments":{"action":"images"}
            }}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
                "name":"vm","arguments":{"action":"list"}
            }}),
        ] {
            writeln!(input, "{message}").expect("request");
        }
    }
    let output = child.wait_with_output().expect("responses");
    assert!(
        output.status.success(),
        "server failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .expect("utf8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json rpc"))
        .collect();
    let response = replies
        .iter()
        .find(|value| value["id"] == 2)
        .expect("vm response");
    assert_eq!(response["result"]["structuredContent"]["action"], "images");
    assert_eq!(response["result"]["structuredContent"]["image_count"], 0);
    assert_eq!(response["result"]["isError"], false);
    let inventory = replies
        .iter()
        .find(|value| value["id"] == 3)
        .expect("vm list response");
    assert_eq!(inventory["result"]["isError"], false);
    assert_eq!(
        inventory["result"]["structuredContent"]["instances"],
        json!([])
    );
}

use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn stdio_initialize_list_and_call_use_the_real_protocol() {
    let workspace = tempfile::tempdir().expect("create isolated fixture root");
    let private = tempfile::tempdir().expect("isolated state");
    fs::write(workspace.path().join("hello.txt"), "test text").expect("write fixture");
    fs::write(
        workspace.path().join("image.png"),
        b"\x89PNG\r\n\x1a\nfixture",
    )
    .expect("image fixture");
    fs::write(workspace.path().join(".env"), "do not expose").expect("write blocked fixture");
    fs::write(
        workspace.path().join("AGENTS.md"),
        "Test workspace instructions",
    )
    .expect("instructions fixture");
    fs::create_dir_all(workspace.path().join(".ai-bridge")).expect("bridge fixture");
    fs::write(
        workspace.path().join(".ai-bridge/handoff-run-state.json"),
        r#"{"state":"completed","plan_hash":"abcd1234","iteration":3,"exit_code":0}"#,
    )
    .expect("handoff fixture");

    let mut child = Command::new(env!("CARGO_BIN_EXE_novagpt"))
        .arg("--root")
        .arg(workspace.path())
        .env(
            if cfg!(windows) {
                "LOCALAPPDATA"
            } else {
                "XDG_STATE_HOME"
            },
            private.path(),
        )
        .arg("stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start nova server");
    {
        let mut input = child.stdin.take().expect("take stdin");
        let messages = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "clientInfo":{"name":"nova-smoke","version":"0.0.1"}
            }}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
                "name":"read","arguments":{"path":"hello.txt"}
            }}),
            json!({"jsonrpc":"2.0","id":55,"method":"tools/call","params":{
                "name":"grep","arguments":{"pattern":"test\\s+text","max_results":5}
            }}),
            json!({"jsonrpc":"2.0","id":56,"method":"tools/call","params":{
                "name":"grep","arguments":{"pattern":"("}
            }}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
                "name":"read","arguments":{"path":".env"}
            }}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
                "name":"vm","arguments":{"action":"images"}
            }}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{
                "name":"subagent_status","arguments":{}
            }}),
            json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{
                "name":"subagent_wait","arguments":{"id":"agent-unknown","max_wait_seconds":1}
            }}),
            json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{
                "name":"subagent_finished","arguments":{
                    "id":"agent-unknown","code":"ABC123","result":"should be rejected"
                }
            }}),
            json!({"jsonrpc":"2.0","id":15,"method":"tools/call","params":{
                "name":"subagent_apply_patch","arguments":{
                    "id":"agent-unknown","code":"ABC123",
                    "patch":"--- a/hello.txt\n+++ b/hello.txt\n@@ -1 +1 @@\n-test text\n+changed\n"
                }
            }}),
            json!({"jsonrpc":"2.0","id":16,"method":"tools/call","params":{
                "name":"subagent_create_file","arguments":{
                    "id":"agent-unknown","code":"ABC123",
                    "path":"new-file.txt","content":"must not create"
                }
            }}),
            json!({"jsonrpc":"2.0","id":17,"method":"tools/call","params":{
                "name":"subagent_progress","arguments":{
                    "id":"agent-unknown","code":"fixture","kind":"working"
                }
            }}),
            json!({"jsonrpc":"2.0","id":18,"method":"tools/call","params":{
                "name":"subagent_activity","arguments":{"id":"agent-unknown"}
            }}),
            json!({"jsonrpc":"2.0","id":19,"method":"tools/call","params":{
                "name":"subagent_activity_wait","arguments":{
                    "id":"agent-unknown","after_sequence":0,"epoch":1,"max_wait_seconds":1
                }
            }}),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{
                "name":"view_image","arguments":{"path":"image.png"}
            }}),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{
                "name":"codex_context","arguments":{"target_path":"hello.txt"}
            }}),
            json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{
                "name":"wait_for_handoff","arguments":{"plan_hash":"abcd1234","max_wait_seconds":1}
            }}),
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{
                "name":"export_pro_context","arguments":{
                    "title":"Selected fixture","selected_paths":["hello.txt"]
                }
            }}),
            json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{
                "name":"browser_open","arguments":{}
            }}),
            json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{
                "name":"browser_navigate","arguments":{"url":"https://example.org/"}
            }}),
        ];
        for message in messages {
            writeln!(input, "{message}").expect("send MCP request");
        }
    }
    let output = child.wait_with_output().expect("read MCP output");
    assert!(
        output.status.success(),
        "server exited {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .expect("MCP response must be UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON-RPC response per line"))
        .collect();
    let by_id = |id: i64| {
        replies
            .iter()
            .find(|reply| reply["id"] == id)
            .expect("matching response")
    };
    assert_eq!(by_id(1)["result"]["serverInfo"]["name"], "novagpt");
    assert_eq!(
        by_id(1)["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    let listed = by_id(2)["result"]["tools"]
        .as_array()
        .expect("tools/list array");
    for name in [
        "read",
        "grep",
        "write",
        "view_image",
        "git",
        "git_status",
        "git_diff",
        "show_changes",
        "bash",
        "read_output",
        "apply_patch",
        "import_file",
        "browser_tabs",
        "browser_tab_read",
        "runtime_status",
        "reconnect_workspace",
        "codex_context",
        "server_config",
        "list_workspaces",
        "workspace_snapshot",
        "inspect_workspace",
        "handoff_to_agent",
        "read_handoff",
        "wait_for_handoff",
        "export_pro_context",
        "load_skill",
        "vm",
        "vm_image",
        "vm_iso",
        "vm_snapshot",
        "vm_desktop_screenshot",
        "vm_desktop_input",
        "vm_guest_status",
        "vm_exec",
        "vm_upload",
        "vm_download",
        "browser_open",
        "browser_navigate",
        "browser_read",
        "browser_screenshot",
        "browser_inspect",
        "browser_viewport",
        "browser_click",
        "browser_type",
        "browser_console",
        "browser_close",
        "subagent_spawn",
        "subagent_message",
        "subagent_resume",
        "subagent_browser_diagnostics",
        "subagent_status",
        "subagent_wait",
        "subagent_finished",
        "subagent_progress",
        "subagent_activity",
        "subagent_activity_wait",
        "subagent_apply_patch",
        "subagent_create_file",
        "subagent_result",
        "subagent_cancel",
    ] {
        assert!(
            listed.iter().any(|tool| tool["name"] == name),
            "missing tool: {name}"
        );
    }
    let development_only = cfg!(all(debug_assertions, any(unix, windows)));
    assert_eq!(
        listed.iter().any(|tool| tool["name"] == "debug_restart"),
        development_only,
        "debug_restart must not exist in production tool discovery"
    );
    assert_eq!(listed.len(), if development_only { 66 } else { 65 });
    // MCP server tool registration is distinct from the ChatGPT client's
    // selected connector schema. Ensure new callers can discover the actual
    // arguments for optional authenticated no-write capability probes.
    let tool = |name: &str| {
        listed
            .iter()
            .find(|value| value["name"] == name)
            .expect("registered tool")
    };
    assert!(tool("subagent_spawn")["inputSchema"]["properties"]["connector_name"].is_object());
    assert!(tool("subagent_spawn")["inputSchema"]["properties"]["vm_image"].is_object());
    assert!(tool("vm")["inputSchema"]["properties"]["networks"].is_object());
    assert!(tool("vm")["inputSchema"]["properties"]["installer_iso"].is_object());
    assert!(tool("vm")["inputSchema"]["properties"]["force"].is_object());
    assert!(tool("vm_snapshot")["inputSchema"]["properties"]["action"].is_object());
    assert!(tool("vm_desktop_input")["inputSchema"]["properties"]["keys"].is_object());
    assert!(tool("vm_exec")["inputSchema"]["properties"]["credential"].is_object());
    assert!(tool("vm_upload")["inputSchema"]["properties"]["guest_path"].is_object());
    assert!(tool("vm_download")["inputSchema"]["properties"]["guest_path"].is_object());
    assert!(tool("subagent_apply_patch")["inputSchema"]["properties"]["probe"].is_object());
    assert!(tool("subagent_create_file")["inputSchema"]["properties"]["probe"].is_object());
    assert!(
        tool("subagent_spawn")["description"]
            .as_str()
            .unwrap_or_default()
            .contains("OPTIONAL parent-selected")
    );
    assert_eq!(by_id(17)["result"]["isError"], true);
    assert_eq!(by_id(18)["result"]["isError"], true);
    assert_eq!(by_id(19)["result"]["isError"], true);
    assert_eq!(by_id(15)["result"]["isError"], true);
    assert_eq!(by_id(16)["result"]["isError"], true);
    assert!(!workspace.path().join("new-file.txt").exists());
    assert_eq!(
        fs::read_to_string(workspace.path().join("hello.txt")).unwrap(),
        "test text"
    );
    assert_eq!(by_id(13)["result"]["isError"], true);
    assert_eq!(by_id(14)["result"]["isError"], true);
    assert_eq!(by_id(3)["result"]["structuredContent"]["text"], "test text");
    assert_eq!(by_id(55)["result"]["isError"], false);
    // rmcp 3.11+ moves non-object structuredContent to the first text block
    // for peers negotiating MCP 2025-11-25 (which requires an object there).
    // Newer peers may receive the same JSON array in structuredContent.
    let grep_result = &by_id(55)["result"];
    let grep_hits: Vec<Value> = if let Some(hits) = grep_result["structuredContent"].as_array() {
        hits.clone()
    } else {
        assert!(
            grep_result.get("structuredContent").is_none(),
            "legacy grep response must not expose non-object structuredContent"
        );
        serde_json::from_str(
            grep_result["content"][0]["text"]
                .as_str()
                .expect("legacy grep results must appear in a text block"),
        )
        .expect("legacy grep text must contain the JSON hits array")
    };
    assert_eq!(grep_hits.len(), 1);
    assert_eq!(grep_hits[0]["path"], "hello.txt");
    assert_eq!(grep_hits[0]["line"], 1);
    assert_eq!(by_id(56)["result"]["isError"], true);
    assert_eq!(
        by_id(7)["result"]["structuredContent"]["mime_type"],
        "image/png"
    );
    assert_eq!(by_id(7)["result"]["content"][0]["type"], "image");
    assert_eq!(by_id(11)["result"]["isError"], true);
    assert_eq!(by_id(12)["result"]["isError"], true);
    assert_eq!(by_id(10)["result"]["isError"], false);
    assert_eq!(
        by_id(10)["result"]["structuredContent"]["files_included"][0],
        "hello.txt"
    );
    assert_eq!(
        by_id(9)["result"]["structuredContent"]["awaited_completed"],
        true
    );
    assert_eq!(
        by_id(8)["result"]["structuredContent"]["instructions_changed"],
        true
    );
    assert!(
        by_id(8)["result"]["structuredContent"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Test workspace instructions")
    );
    assert_eq!(by_id(4)["result"]["isError"], true);
    assert!(
        by_id(4)["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("blocked")
    );
    for id in [5, 6] {
        assert_eq!(by_id(id)["result"]["isError"], true);
        assert!(
            by_id(id)["result"]["structuredContent"]["error"]
                .as_str()
                .unwrap_or("")
                .contains("disabled")
        );
    }
}

#[test]
fn browser_config_and_shell_are_both_available_without_mode_flags() {
    let workspace = tempfile::tempdir().expect("workspace");
    let private = tempfile::tempdir().expect("private state");
    let directory = private.path().join("NovaGPT");
    fs::create_dir(&directory).expect("global configuration directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    // A non-Chrome executable ensures this fixture never opens a real
    // browser or account; browser and shell remain independent.
    fs::write(
        directory.join("config.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "port": 8787,
            "browser_enabled": true,
            "chrome_executable": env!("CARGO_BIN_EXE_novagpt")
        }))
        .expect("config json"),
    )
    .expect("write config");
    let mut child = Command::new(env!("CARGO_BIN_EXE_novagpt"))
        .arg("--root")
        .arg(workspace.path())
        .env(
            if cfg!(windows) {
                "LOCALAPPDATA"
            } else {
                "XDG_STATE_HOME"
            },
            private.path(),
        )
        .arg("stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("server");
    {
        let mut input = child.stdin.take().expect("stdin");
        for item in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"browser-bash-decoupling","version":"0.1"}
            }}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":"server_config","arguments":{}
            }}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
                "name":"bash","arguments":{"command":"echo NOVAGPT_UNCONDITIONAL_SHELL"}
            }}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
                "name":"browser_open","arguments":{}
            }}),
        ] {
            writeln!(input, "{item}").expect("request");
        }
    }
    let output = child.wait_with_output().expect("server responses");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let responses: Vec<Value> = String::from_utf8(output.stdout)
        .expect("utf8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json rpc"))
        .collect();
    let response = |id: i64| {
        responses
            .iter()
            .find(|message| message["id"] == id)
            .expect("response")
    };
    let flags = &response(2)["result"]["structuredContent"];
    assert_eq!(flags["bash_enabled"], true);
    assert_eq!(flags["dedicated_browser_enabled"], true);
    assert_eq!(response(3)["result"]["isError"], false);
    let shell_output = response(3)["result"]["structuredContent"]["stdout"]
        .as_str()
        .unwrap_or("");
    assert!(
        shell_output.contains("NOVAGPT_UNCONDITIONAL_SHELL"),
        "{shell_output}"
    );
    assert_eq!(response(4)["result"]["isError"], true);
    let browser_error = response(4)["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap_or("");
    assert!(!browser_error.contains("disabled"), "{browser_error}");
    assert!(browser_error.contains("Chrome"), "{browser_error}");
    // Profile acquisition, not personal Chrome: dedicated owned marker only.
    assert!(
        directory
            .join("browser")
            .join("novagpt-browser-owner")
            .is_file()
    );
}

#[test]
fn legacy_bash_mode_cli_option_is_removed() {
    let output = Command::new(env!("CARGO_BIN_EXE_novagpt"))
        .args(["--bash-mode", "full", "doctor"])
        .output()
        .expect("invoke CLI");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument"));
}

#[test]
fn local_debug_restart_command_is_absent_from_release_help() {
    let output = Command::new(env!("CARGO_BIN_EXE_novagpt"))
        .arg("--help")
        .output()
        .expect("NovaGPT CLI help");
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).expect("UTF-8 help");
    assert_eq!(
        help.contains("debug-restart"),
        cfg!(all(debug_assertions, any(unix, windows))),
        "release builds must not expose the debug-restart command"
    );
}
