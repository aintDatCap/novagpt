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
        let agents = self
            .browser
            .as_ref()
            .map(|browser| -> io::Result<_> {
                let agent_audit = audit.clone();
                let agent_usage = usage.clone();
                let manager = AgentManager::new(
                    workspaces.clone(),
                    Arc::new(ChatGptBackend::new(browser.clone())),
                )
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
