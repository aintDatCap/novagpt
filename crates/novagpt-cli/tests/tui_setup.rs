use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn setup_requires_interactive_terminal_and_never_writes_unattended() {
    let workspace = tempfile::tempdir().expect("workspace");
    let output = Command::new(env!("CARGO_BIN_EXE_novagpt"))
        .arg("--root")
        .arg(workspace.path())
        .arg("--setup")
        .stdin(Stdio::null())
        .output()
        .expect("run setup");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("interactive terminal"));
    assert!(!workspace.path().join(".novagpt").exists());
}

#[test]
fn omitted_root_uses_cwd_for_explicit_stdio_transport() {
    let workspace = tempfile::tempdir().expect("workspace");
    let private = tempfile::tempdir().expect("isolated state");
    fs::write(workspace.path().join("cwd.txt"), "from cwd").expect("fixture");
    let mut child = Command::new(env!("CARGO_BIN_EXE_novagpt"))
        .current_dir(workspace.path())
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
        .expect("start stdio");
    let mut input = child.stdin.take().expect("stdin");
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"cwd-test","version":"0.0.1"}
        }}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"read","arguments":{"path":"cwd.txt"}
        }}),
    ] {
        writeln!(input, "{request}").expect("RPC");
    }
    drop(input);
    let result = child.wait_with_output().expect("RPC results");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let responses: Vec<Value> = String::from_utf8(result.stdout)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid RPC"))
        .collect();
    assert_eq!(
        responses.iter().find(|v| v["id"] == 2).expect("result")["result"]["structuredContent"]["text"],
        "from cwd"
    );
}

#[test]
fn vm_list_uses_default_store_and_respects_cli_override_without_enabling_mcp() {
    let workspace = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let explicit = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_novagpt"))
            .arg("--root")
            .arg(workspace.path())
            .env(
                if cfg!(windows) {
                    "LOCALAPPDATA"
                } else {
                    "XDG_STATE_HOME"
                },
                state.path(),
            )
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    assert_eq!(run(&["vm-list"]), json!([]));
    let default = state.path().join("NovaGPT").join("vm-store");
    assert!(default.join("novagpt-vm-owner").is_file());
    assert_eq!(
        run(&["--vm-home", explicit.path().to_str().unwrap(), "vm-list"]),
        json!([])
    );
    assert!(explicit.path().join("novagpt-vm-owner").is_file());
    assert_eq!(run(&["doctor", "--json"])["vm_configured"], false);
}

#[test]
fn different_workspaces_use_same_global_settings_without_local_config() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let global = state.path().join("NovaGPT");
    fs::create_dir(&global).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&global, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        global.join("config.json"),
        serde_json::json!({
            "version": 1, "port": 9193, "vm_enabled": true, "vm_home": state.path().join("vms"),
            "chatgpt_project_url": "https://chatgpt.com/g/g-p-abc123/project",
            "future_setting": {"active": true}
        })
        .to_string(),
    )
    .unwrap();
    for root in [first.path(), second.path()] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_novagpt"));
        command.arg("--root").arg(root).args(["doctor", "--json"]);
        command.env(
            if cfg!(windows) {
                "LOCALAPPDATA"
            } else {
                "XDG_STATE_HOME"
            },
            state.path(),
        );
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let parsed: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(parsed["vm_configured"], true);
        assert!(!root.join(".novagpt/config.json").exists());
    }
}
