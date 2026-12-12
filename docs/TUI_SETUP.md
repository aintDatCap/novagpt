# NovaGPT terminal interface

NovaGPT's interactive terminal interface (TUI) has five pages: **Overview**, **Activity**, **Settings**, **Usage** and **VMs**. Open it with `novagpt`, or run `novagpt --setup` for first-time configuration in the same Settings editor. Use `--root /absolute/path/to/project` to select a different workspace.

## Navigation

| Key | Action |
| --- | --- |
| `Tab` / `Shift+Tab` | Switch between pages |
| `↑` / `↓` | Select actions/settings or scroll events |
| `Enter` | Run an action, edit a field, or confirm |
| `Esc` | Close a dialog or cancel an edit |
| `s` | Save settings (with confirmation) |
| `a` | Show or hide advanced actions on Overview |
| `?` | Show help |
| `q` / `Ctrl+C` | Quit and restore the terminal |
| `PgUp` / `PgDn` | Scroll Activity events |
| `h` (Activity) | Toggle live activity and the last 2,000 saved audit events |
| `e` (Activity) | Confirm ZSTD support-log export |
| `Ctrl+O` (any page) | List saved ChatGPT sessions and reopen one |

## Overview

- **Start MCP HTTP:** Start the local authenticated server on the saved port. When **Automatic ngrok** is enabled, this also starts the owned tunnel.
- **Start MCP + ngrok:** Explicitly start the server and tunnel, even if automatic ngrok is disabled in Settings.
- **Stop MCP HTTP:** Stop the server owned by this TUI instance, after confirmation.
- **Show / copy ChatGPT URL:** Reveal the complete private URL only after the server and tunnel are ready. Press **C** in the dialog to copy it. NovaGPT selects Wayland (`wl-copy`), X11 (`xclip`/`xsel`), WSL (`clip.exe`), macOS (`pbcopy`) or Windows (`clip.exe`) as appropriate. On Linux, install the appropriate clipboard utility if it is absent; the dialog displays an error instead of reporting a false success.
- **Diagnostics and optional tools:** Verify workspace status, inspect VM images when enabled, or launch the dedicated browser login flow.
- **Show subagent Chrome:** When MCP is running with ChatGPT Browser enabled, explicitly bring one existing subagent tab to the foreground without navigating or changing its work. If none exists, open a separate blank browsing tab in the same owned Chrome. This requires the desktop to allow window focus; it never opens a second browser profile. The separate manual-login action remains available only while MCP is stopped.
- **ChatGPT sessions (Ctrl+O):** List the conversations NovaGPT opened and reopen one. All saved conversations, including legacy TUI chat records, open in the dedicated browsing tab. Reopening never resubmits an earlier prompt.

The advanced Overview actions also offer **Browse saved audit logs** and **Export support logs (ZSTD)**. Export asks for consent (No by default), creates a private file in the application-state exports directory, and never uploads or copies it automatically. Review the archive before sharing.

If ngrok is **missing** when starting a tunnel, NovaGPT asks whether to install it using an available supported system package manager. The confirmation defaults to **No**. The installer needs the user's explicit consent, and ngrok account authentication remains a separate manual step. See the [ngrok setup guide](INSTALLATION.md#configure-ngrok-for-chatgpt-access).

The session index (`chat-sessions.json`) is owner-private and contains only opaque ids, conversation URLs and timestamps — never prompts, replies, cookies or tokens. A damaged or oversized index is ignored instead of being used.

## VMs

Enable VMs in Settings and save. The VMs page lists registered disposable instances and approved base images. Use `r` to refresh, `s` to start, `p` for graceful shutdown, `f` for forced shutdown, `t` to restart, `d` to delete, `l` to list snapshots, `c` to create a snapshot, `a` to restore one, and `n` to create a fork of the selected approved base. Destructive operations require confirmation. Snapshot support depends on the backend and firmware. Stop MCP before modifying VMs from this page; read-only inventory remains available while MCP owns the manager. Explicitly registered persistent libvirt guests appear separately by name, support local start (`s`), graceful shutdown (`p`) and viewing existing snapshots (`l`), and cannot be deleted or reverted from this tab. Import images and prepare installation media using the local CLI.

## Settings

Settings are shared across the current operating-system user, regardless of the selected workspace. The configuration is stored under the user's private NovaGPT state directory, not inside the project. On the first interactive launch, NovaGPT automatically creates the shared HTTP token in private user state if it does not already exist; subsequent launches reuse it. No token value appears in Activity or the terminal, and this does not start MCP or ngrok during setup.

- **Interface language:** Automatic (default), English or Italian. Automatic follows the system locale when Italian is detected, otherwise falls back to English. Missing language preferences also default to Automatic.
- **HTTP port:** Defaults to `8787`.
- **Start MCP automatically when NovaGPT opens:** Off by default. When enabled, normal TUI startup launches the server with the saved connection preferences. Guided `--setup` never auto-starts MCP.
- **Automatic ngrok:** When enabled, starting MCP normally also starts an owned ngrok tunnel.
- **ngrok hostname:** Optional hostname already assigned to your ngrok account; only the hostname is accepted, without a scheme or path.
- **Browser and virtual machines:** Disabled by default; enable only when needed. The default VM store is `$XDG_STATE_HOME/NovaGPT/vm-store` (or `~/.local/state/NovaGPT/vm-store`) on Linux and `%LOCALAPPDATA%\\NovaGPT\\vm-store` on Windows. Set a custom absolute path in Settings or use `novagpt vm-set-home --path PATH`; clear the setting to return to the default. `--vm-home PATH` overrides the saved path for a single invocation. Existing stores are never migrated automatically.
- **ChatGPT subagent project URL:** Optional override, such as `https://chatgpt.com/g/g-p-abc123/project`. Leave it blank for the default: NovaGPT searches for or creates the project **NovaGPT - subagents** in the visible, authenticated Chrome session on the first new subagent chat and reuses it afterward. If project setup cannot be verified, NovaGPT blocks the new worker without sending its prompt; complete any required login or verification manually. Existing chats are not moved, and deleting the project is always a user action in ChatGPT. A supplied URL is never auto-created; the first prompt must remain in that selected project.
- **Authorized directories:** Add or remove existing directories explicitly.
- **Discard changes:** Restore the last saved settings in both regular mode and setup.

The former `--novagpt-source` option and workspace settings importer are removed. Enter the desired port and ngrok preferences in Settings; older workspace-local files are not read, modified or deleted.

For compatibility with settings written by a newer NovaGPT release, unknown `config.json` fields are preserved when loading and saving. Known fields and the configuration version are still validated. Missing saved optional allowed roots are ignored with a warning until the settings are saved again; no missing root is registered in the current server. Invalid relative paths, existing non-directories and explicitly supplied invalid roots still fail closed. Set subagent_max_active (1–12) and subagent_max_queued (0–12) in the private config.json to tune concurrency; both default to 6. An older binary released before this behavior was implemented may still fail to load newer settings; update that binary rather than deleting configuration fields.

Changes remain in a draft until saved with `s`. During setup, pressing **s** opens the save and launcher-install confirmation directly; **Enter** accepts this non-destructive save (or select **No** to cancel). Other sensitive confirmations, including installing ngrok, still default to **No**. Enabling Automatic ngrok and/or Start MCP automatically never starts either service during setup and does not prevent saving. If saving fails, the reason appears in a dialog without changing the saved settings. Most changes that affect the running server require stopping and restarting MCP; changing the TUI language or auto-start setting does not alter the already-running server.

## Activity and diagnostics

Activity shows bounded lifecycle and operational events with timestamps. **Logs and diagnostics are always in English**, regardless of the selected interface language. TUI labels and prompts may be translated into Italian.

Use `novagpt logs tail --lines 500` to inspect retained events, `novagpt logs export --output /new/path/support.log.zst` to create a compressed support archive, or `novagpt doctor --json` for diagnostics. The old `audit.1.log` and other legacy raw segments are not read or exported. Tokens, full connector URLs, and private file contents should never appear in logs.

## Security

NovaGPT's MCP server allows authorized clients to work on local files and invoke host-shell commands. Host commands are not sandboxed; the connector URL grants powerful access. Reveal or copy the protected ChatGPT URL only when needed, and never share it with untrusted people.

To connect ChatGPT, follow [Install and connect NovaGPT](INSTALLATION.md). For architecture and known limitations, see [ARCHITECTURE.md](ARCHITECTURE.md).
