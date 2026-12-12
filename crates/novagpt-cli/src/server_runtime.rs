//! Single CLI/TUI composition root for optional services and persistent metadata.
use novagpt_agents::{AgentManager, ChatGptBackend};
use novagpt_browser::{BrowserBridge, ChatGptBrowser};
use novagpt_core::WorkspaceRegistry;
use novagpt_mcp::{AuditTrail, NovaExtras, UsageProfiler};
use novagpt_vm::VmManager;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::runtime::Handle;

#[derive(Default)]
pub(crate) struct RuntimeComponents {
    pub vm: Option<VmManager>,
    pub browser: Option<ChatGptBrowser>,
    pub browser_bridge: Option<BrowserBridge>,
    pub usage_enabled: bool,
    pub agent_limits: Option<(usize, usize)>,
}

impl RuntimeComponents {
    /// Local commands do not acquire the audit/agent-history leases.
    pub fn offline(self) -> NovaExtras {
        NovaExtras {
            vm: self.vm,
            ..Default::default()
        }
    }

    pub fn serve(
        self,
        workspaces: &WorkspaceRegistry,
        audit_dir: PathBuf,
        runtime: Handle,
    ) -> io::Result<NovaExtras> {
        let audit = AuditTrail::persistent(audit_dir.clone())?;
        let usage = if self.usage_enabled {
            UsageProfiler::persistent(audit_dir.clone())?
        } else {
            UsageProfiler::disabled()
        };
        if let Some(browser) = &self.browser {
            let browser_audit = audit.clone();
            browser
                .set_stage_reporter(move |id, stage| {
                    if let Some((name, failed)) = browser_audit_stage(stage) {
                        browser_audit.record_agent(name, failed, id);
                    }
                })
                .map_err(io::Error::other)?;
        }
        let agents = self
            .browser
            .as_ref()
            .map(|browser| -> io::Result<_> {
                let agent_audit = audit.clone();
                let agent_usage = usage.clone();
                let manager = AgentManager::new(
                    workspaces.clone(),
                    Arc::new(ChatGptBackend::new(browser.clone())),
                );
                let manager = if let Some((active, queued)) = self.agent_limits {
                    manager
                        .with_limits(active, queued)
                        .map_err(io::Error::other)?
                } else {
                    manager
                };
                let manager = manager
                    .with_history(audit_dir.join("agent-history.json"))?
                    .with_diagnostic_reporter(move |id, stage| {
                        agent_audit.record_agent(stage.audit_name(), stage.is_failure(), id)
                    })
                    .with_usage_reporter(move |id, repo, input, output, failed| {
                        agent_usage.observe_model_turn(id, repo, input, output, failed)
                    })
                    .with_conversation_recorder(move |id, url| {
                        let id = id.to_owned();
                        let url = url.to_owned();
                        runtime.spawn_blocking(move || {
                            if let Ok(store) = crate::sessions::SessionStore::open_default() {
                                let _ = store.record(
                                    crate::sessions::SessionKind::Subagent,
                                    &id,
                                    &url,
                                    None,
                                );
                            }
                        });
                    });
                Ok(match &self.vm {
                    Some(vm) => manager.with_vm_manager(vm.clone()),
                    None => manager,
                })
            })
            .transpose()?;
        Ok(NovaExtras {
            vm: self.vm,
            agents,
            browser: self.browser,
            browser_bridge: self.browser_bridge,
            audit,
            usage,
            ..Default::default()
        })
    }
}

/// Persist only reviewed static stage labels, never flags or free text.
fn browser_audit_stage(stage: &str) -> Option<(&'static str, bool)> {
    Some(match stage {
        "tab_opened" => ("browser_agent_tab_opened", false),
        "send_started" => ("browser_agent_send_started", false),
        "composer_ready" => ("browser_agent_composer_ready", false),
        "tab_interactive" => ("browser_agent_tab_interactive", false),
        "text_verified" => ("browser_agent_text_verified", false),
        "send_mouse_dispatched" => ("browser_agent_send_dispatched", false),
        "send_dispatch_uncertain" => ("browser_agent_dispatch_uncertain", true),
        "submission_observed" => ("browser_agent_submission_observed", false),
        "submission_ack_timeout" => ("browser_agent_ack_timeout", true),
        "reply_read_retry" => ("browser_agent_read_retry", true),
        "reply_read_timeout" => ("browser_agent_read_timeout", true),
        "reply_read_protocol" => ("browser_agent_read_protocol", true),
        "reply_read_unavailable" => ("browser_agent_read_unavailable", true),
        "reply_read_recovered" => ("browser_agent_read_recovered", false),
        "reply_read_exhausted" => ("browser_agent_read_exhausted", true),
        "reply_poll_heartbeat" => ("browser_agent_heartbeat", false),
        "reply_timeout" => ("browser_agent_reply_timeout", true),
        "reply_completed" => ("browser_agent_reply_completed", false),
        "manual_check_required" | "manual_check_after_send" | "manual_before_submit" => {
            ("browser_agent_manual_check", true)
        }
        "navigation_timeout" => ("browser_agent_navigation_timeout", true),
        "composer_unavailable" => ("browser_agent_composer_unavailable", true),
        "page_probe_failed" => ("browser_agent_page_probe_failed", true),
        "send_control_unavailable" => ("browser_agent_send_unavailable", true),
        "recovery_blocked_after_send" => ("browser_agent_recovery_blocked", true),
        "reply_observation_restarted" => ("browser_agent_observation_restarted", false),
        _ => return None,
    })
}

/// Explicit command-line setting, then environment, then saved preference.
fn chrome_choice<'a>(
    explicit: Option<&'a Path>,
    environment: Option<&'a Path>,
    saved: Option<&'a Path>,
) -> Option<&'a Path> {
    explicit.or(environment).or(saved)
}

pub(crate) fn discover_chrome(
    explicit: Option<&Path>,
    saved: Option<&Path>,
) -> io::Result<PathBuf> {
    let environment = std::env::var_os("NOVAGPT_CHROME_PATH").map(PathBuf::from);
    crate::chrome::discover(chrome_choice(explicit, environment.as_deref(), saved))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_audit_only_accepts_known_stage_labels() {
        assert_eq!(
            browser_audit_stage("reply_read_timeout"),
            Some(("browser_agent_read_timeout", true))
        );
        assert_eq!(
            browser_audit_stage("reply_completed"),
            Some(("browser_agent_reply_completed", false))
        );
        assert_eq!(browser_audit_stage("page_state secret=private"), None);
        assert_eq!(browser_audit_stage("arbitrary"), None);
    }

    #[test]
    fn chrome_precedence_is_explicit_environment_saved_then_discovery() {
        let explicit = Path::new("explicit");
        let env = Path::new("environment");
        let saved = Path::new("saved");
        assert_eq!(
            chrome_choice(Some(explicit), Some(env), Some(saved)),
            Some(explicit)
        );
        assert_eq!(chrome_choice(None, Some(env), Some(saved)), Some(env));
        assert_eq!(chrome_choice(None, None, Some(saved)), Some(saved));
        assert_eq!(chrome_choice(None, None, None), None);
    }

    #[tokio::test]
    async fn one_composer_keeps_optional_services_disabled_and_usage_opt_in() {
        let root = tempfile::tempdir().unwrap();
        let private = tempfile::tempdir().unwrap();
        let state = WorkspaceRegistry::new(root.path(), &[]).unwrap();
        let directory = private.path().join("NovaGPT/logs/fixture");
        let offline = RuntimeComponents {
            usage_enabled: true,
            ..Default::default()
        }
        .offline();
        assert!(!offline.usage.enabled());
        assert!(!directory.exists());
        let extras = RuntimeComponents::default()
            .serve(&state, directory.clone(), Handle::current())
            .unwrap();
        assert!(extras.agents.is_none());
        assert!(extras.browser.is_none());
        assert!(extras.vm.is_none());
        assert!(!extras.usage.enabled());
        drop(extras);
        let enabled = RuntimeComponents {
            usage_enabled: true,
            ..Default::default()
        }
        .serve(&state, directory, Handle::current())
        .unwrap();
        assert!(enabled.usage.enabled());
    }
}
