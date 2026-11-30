//! Local VM inventory and keyboard interactions. No raw hypervisor commands.
use super::model::{Effect, ServerState};
use crate::{i18n::Language, settings::LocalSettings};
use crossterm::event::KeyCode;
use novagpt_vm::{VmBackend, VmBootProfile, VmCreate, VmImage, VmInstance, VmManager, VmState};
use ratatui::{
    Frame,
    layout::Rect,
    layout::{Constraint, Direction, Layout},
    style::{Modifier, Style},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};

fn tr(lang: Language, en: &'static str, it: &'static str) -> &'static str {
    match lang {
        Language::English => en,
        Language::Italian => it,
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Refresh,
    Start(String),
    Graceful(String),
    Force(String),
    Restart(String),
    Create(String),
    Delete(String),
    List(String),
    Snapshot(String, String),
    Restore(String, String),
    DeleteSnapshot(String, String),
}
impl Action {
    pub fn mutates(&self) -> bool {
        !matches!(self, Self::Refresh | Self::List(_))
    }
}
#[derive(Debug, Default)]
pub(super) struct Inventory {
    pub images: Vec<VmImage>,
    pub instances: Vec<VmInstance>,
    pub snapshots: Option<(String, Vec<String>)>,
}
#[derive(Default)]
pub(super) struct VmTab {
    pub inventory: Inventory,
    pub busy: bool,
    pub error: Option<String>,
    selected: usize,
    pending: Option<Action>,
    naming: Option<String>,
    name: String,
}
fn snapshot_supported(instance: &VmInstance, images: &[VmImage]) -> bool {
    instance.backend == VmBackend::Qemu
        && instance.state == VmState::Stopped
        && images.iter().any(|i| {
            i.name == instance.image
                && (i.boot_profile == VmBootProfile::Legacy
                    || (i.boot_profile == VmBootProfile::LinuxUefi
                        && cfg!(target_os = "linux")
                        && instance.installer_iso.is_none()))
        })
}
pub(super) fn mutation_allowed(server: ServerState) -> bool {
    server == ServerState::Stopped
}
impl VmTab {
    pub fn editing(&self) -> bool {
        self.pending.is_some() || self.naming.is_some()
    }
    fn len(&self) -> usize {
        self.inventory.instances.len()
            + self.inventory.images.len()
            + self
                .inventory
                .snapshots
                .as_ref()
                .map_or(0, |(_, names)| names.len())
    }
    pub fn request(
        &mut self,
        config: &LocalSettings,
        server: ServerState,
        action: Action,
    ) -> Option<Effect> {
        if self.busy {
            return None;
        }
        if !config.vm_enabled {
            self.error = Some("disabled".into());
            return None;
        }
        if action.mutates() && !mutation_allowed(server) {
            self.error = Some("locked".into());
            return None;
        }
        self.busy = true;
        self.error = None;
        Some(Effect::VmTab(config.clone(), action))
    }
    pub fn complete(&mut self, result: Result<Inventory, String>) {
        self.busy = false;
        match result {
            Ok(inventory) => {
                self.inventory = inventory;
                self.selected = self.selected.min(self.len().saturating_sub(1));
                self.error = None;
            }
            Err(error) => {
                // Invalidate stale selections, particularly after partial failures.
                self.inventory = Inventory::default();
                self.selected = 0;
                self.error = Some(error);
            }
        }
    }
    pub fn key(
        &mut self,
        key: KeyCode,
        config: &LocalSettings,
        server: ServerState,
    ) -> Option<Effect> {
        if let Some(action) = self.pending.clone() {
            match key {
                KeyCode::Char('y') => {
                    self.pending = None;
                    return self.request(config, server, action);
                }
                KeyCode::Esc | KeyCode::Char('n') => self.pending = None,
                _ => {}
            }
            return None;
        }
        if let Some(id) = self.naming.clone() {
            match key {
                KeyCode::Esc => self.naming = None,
                KeyCode::Backspace => {
                    self.name.pop();
                }
                KeyCode::Char(c)
                    if self.name.len() < 64
                        && (c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
                {
                    self.name.push(c)
                }
                KeyCode::Enter if !self.name.is_empty() => {
                    self.naming = None;
                    return self.request(config, server, Action::Snapshot(id, self.name.clone()));
                }
                _ => {}
            }
            return None;
        }
        if self.busy {
            return None;
        }
        match key {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.len().saturating_sub(1)),
            KeyCode::Char('r') => return self.request(config, server, Action::Refresh),
            _ => {}
        }
        let action = if let Some(vm) = self.inventory.instances.get(self.selected) {
            let id = vm.id.clone();
            if id.starts_with("libvirt-") {
                let action = match key {
                    KeyCode::Char('s') if vm.state == VmState::Stopped => Action::Start(id),
                    KeyCode::Char('p') if vm.state == VmState::Running => Action::Graceful(id),
                    KeyCode::Char('l') => Action::List(id),
                    KeyCode::Char('s' | 'p' | 'f' | 't' | 'd' | 'c') => {
                        self.error = Some("unsupported".into());
                        return None;
                    }
                    _ => return None,
                };
                return self.request(config, server, action);
            }
            match key {
                KeyCode::Char('s') if vm.state == VmState::Stopped => Action::Start(id),
                KeyCode::Char('p') if vm.state == VmState::Running => Action::Graceful(id),
                KeyCode::Char('f') if vm.state == VmState::Running => Action::Force(id),
                KeyCode::Char('t') if vm.state == VmState::Running => Action::Restart(id),
                KeyCode::Char('d') => Action::Delete(id),
                KeyCode::Char('l') if snapshot_supported(vm, &self.inventory.images) => {
                    Action::List(id)
                }
                KeyCode::Char('c') if snapshot_supported(vm, &self.inventory.images) => {
                    if !mutation_allowed(server) {
                        self.error = Some("locked".into());
                        return None;
                    }
                    self.name.clear();
                    self.naming = Some(id);
                    return None;
                }
                KeyCode::Char('s' | 'p' | 'f' | 't' | 'l' | 'c') => {
                    self.error = Some("unsupported".into());
                    return None;
                }
                _ => return None,
            }
        } else if let Some(image) = self
            .inventory
            .images
            .get(self.selected - self.inventory.instances.len())
        {
            if key != KeyCode::Char('n') {
                return None;
            }
            Action::Create(image.name.clone())
        } else if let Some((id, names)) = &self.inventory.snapshots {
            if id.starts_with("libvirt-") {
                if matches!(key, KeyCode::Char('a' | 'd')) {
                    self.error = Some("unsupported".into());
                }
                return None;
            }
            let name = names
                .get(self.selected - self.inventory.instances.len() - self.inventory.images.len())?
                .clone();
            match key {
                KeyCode::Char('a') => Action::Restore(id.clone(), name),
                KeyCode::Char('d') => Action::DeleteSnapshot(id.clone(), name),
                _ => return None,
            }
        } else {
            return None;
        };
        if action.mutates() && !mutation_allowed(server) {
            self.error = Some("locked".into());
            return None;
        }
        if matches!(
            action,
            Action::Force(_) | Action::Delete(_) | Action::Restore(..) | Action::DeleteSnapshot(..)
        ) {
            self.pending = Some(action);
            None
        } else {
            self.request(config, server, action)
        }
    }
}

pub(super) async fn execute(vm: VmManager, action: Action) -> Result<Inventory, String> {
    async fn run(vm: &VmManager, action: Action) -> novagpt_vm::VmResult<Inventory> {
        let snapshots = match action {
            Action::Refresh => None,
            Action::Start(id) => {
                if id.starts_with("libvirt-") {
                    vm.local_libvirt_power(&id, true).await?;
                } else {
                    vm.start(&id).await?;
                }
                None
            }
            Action::Graceful(id) => {
                if id.starts_with("libvirt-") {
                    vm.local_libvirt_power(&id, false).await?;
                } else {
                    vm.graceful_stop(&id).await?;
                }
                None
            }
            Action::Force(id) => {
                vm.stop(&id).await?;
                None
            }
            Action::Restart(id) => {
                vm.graceful_stop(&id).await?;
                vm.start(&id).await?;
                None
            }
            Action::Create(image) => {
                vm.create(VmCreate {
                    image,
                    cpus: None,
                    memory_mb: None,
                    linux_options: None,
                    installer_iso: None,
                })
                .await?;
                None
            }
            Action::Delete(id) => {
                vm.destroy(&id).await?;
                None
            }
            Action::List(id) => Some(if id.starts_with("libvirt-") {
                vm.local_libvirt_snapshots(&id).await?
            } else {
                vm.snapshot_list(&id).await?
            }),
            Action::Snapshot(id, name) => Some(vm.snapshot_create(&id, &name).await?),
            Action::Restore(id, name) => Some(vm.snapshot_restore(&id, &name).await?),
            Action::DeleteSnapshot(id, name) => Some(vm.snapshot_delete(&id, &name).await?),
        }
        .map(|s| (s.id, s.snapshots.into_iter().map(|s| s.name).collect()));
        Ok(Inventory {
            images: vm.images()?.images,
            instances: vm.instances().await?,
            snapshots,
        })
    }
    run(&vm, action).await.map_err(|e| match e {
        novagpt_vm::VmError::Unsupported(_) => "unsupported".into(),
        novagpt_vm::VmError::Busy => "busy".into(),
        novagpt_vm::VmError::Timeout => "timeout".into(),
        _ => "failed".into(),
    })
}

pub(super) fn hint(lang: Language) -> &'static str {
    tr(
        lang,
        "↑↓ Select • R Refresh • Tab Views",
        "↑↓ Seleziona • R Aggiorna • Tab Schede",
    )
}
pub(super) fn render(
    frame: &mut Frame,
    tab: &VmTab,
    server: ServerState,
    lang: Language,
    area: Rect,
) {
    let detail_height = if area.width < 65 { 6 } else { 4 };
    let slots = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(3),
            Constraint::Length(detail_height.min(area.height.saturating_sub(3))),
        ])
        .split(area);
    let mut items: Vec<ListItem> = Vec::new();
    for vm in &tab.inventory.instances {
        let status = match vm.state {
            VmState::Starting => tr(lang, "starting", "avvio"),
            VmState::Running => tr(lang, "running", "attiva"),
            VmState::Stopped => tr(lang, "stopped", "spenta"),
            VmState::Failed => tr(lang, "failed", "errore"),
        };
        let label = if vm.id.starts_with("libvirt-") {
            format!(
                "{} {} • {status} • {} CPU / {} MiB",
                tr(lang, "Persistent", "Persistente"),
                vm.image,
                vm.cpus,
                vm.memory_mb
            )
        } else if area.width < 68 {
            format!(
                "{status} • {}\n{} • {:?} • {} CPU / {} MiB",
                vm.id, vm.image, vm.backend, vm.cpus, vm.memory_mb
            )
        } else {
            format!(
                "VM {} • {} • {} • {:?} • {} CPU / {} MiB",
                vm.id, vm.image, status, vm.backend, vm.cpus, vm.memory_mb
            )
        };
        items.push(ListItem::new(label));
    }
    for image in &tab.inventory.images {
        items.push(ListItem::new(format!(
            "{} {} • {:?} • {} CPU / {} MiB",
            tr(lang, "Base", "Base"),
            image.name,
            image.backend,
            image.default_cpus,
            image.default_memory_mb
        )));
    }
    if let Some((id, names)) = &tab.inventory.snapshots {
        for name in names {
            items.push(ListItem::new(format!(
                "{} {} / {}",
                tr(lang, "Snapshot", "Snapshot"),
                id,
                name
            )));
        }
    }
    let mut state = ListState::default().with_selected((!items.is_empty()).then_some(tab.selected));
    frame.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).title(tr(
                lang,
                "Owned VMs / approved bases / snapshots",
                "VM gestite / basi approvate / snapshot",
            )))
            .highlight_symbol("› ")
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
        slots[0],
        &mut state,
    );
    let mut detail = if tab.busy {
        tr(lang, "Working…", "Operazione in corso…").to_owned()
    } else if let Some(action) = &tab.pending {
        let (label, target) = match action {
            Action::Force(id) => (tr(lang, "Force stop", "Forza arresto"), id.clone()),
            Action::Delete(id) => (
                tr(lang, "Permanently delete VM", "Elimina definitivamente VM"),
                id.clone(),
            ),
            Action::Restore(id, name) => (
                tr(
                    lang,
                    "Restore snapshot (discard later changes)",
                    "Ripristina snapshot (perdi modifiche successive)",
                ),
                format!("{id} / {name}"),
            ),
            Action::DeleteSnapshot(id, name) => (
                tr(lang, "Delete snapshot", "Elimina snapshot"),
                format!("{id} / {name}"),
            ),
            _ => (
                tr(lang, "Confirm operation", "Conferma operazione"),
                String::new(),
            ),
        };
        format!(
            "{label}: {target}\n{}",
            tr(
                lang,
                "Y confirm / N or Esc cancel",
                "Y conferma / N o Esc annulla"
            )
        )
    } else if let Some(id) = &tab.naming {
        format!(
            "{} {}: {}\n{}",
            tr(lang, "Snapshot name for", "Nome snapshot per"),
            id,
            tab.name,
            tr(
                lang,
                "Enter create / Esc cancel",
                "Invio crea / Esc annulla"
            )
        )
    } else if let Some(vm) = tab.inventory.instances.get(tab.selected) {
        let mut keys = if vm.id.starts_with("libvirt-") {
            match vm.state {
                VmState::Stopped => tr(
                    lang,
                    "S start • L list existing snapshots",
                    "S avvia • L elenca snapshot esistenti",
                ),
                VmState::Running => tr(
                    lang,
                    "P graceful stop • L list existing snapshots",
                    "P spegni • L elenca snapshot esistenti",
                ),
                _ => tr(
                    lang,
                    "L list existing snapshots",
                    "L elenca snapshot esistenti",
                ),
            }
            .to_owned()
        } else {
            match (vm.backend, vm.state) {
                (_, VmState::Running) => tr(
                    lang,
                    "P graceful stop • F force stop • T graceful restart • D delete",
                    "P spegni • F forza arresto • T riavvia • D elimina",
                )
                .to_owned(),
                (_, VmState::Stopped) => {
                    tr(lang, "S start • D delete", "S avvia • D elimina").to_owned()
                }
                _ => tr(
                    lang,
                    "D delete • power controls unsupported in this state/backend",
                    "D elimina • comandi di alimentazione non supportati",
                )
                .to_owned(),
            }
        };
        if vm.id.starts_with("libvirt-") {
            keys.push_str(tr(
                lang,
                "\nPersistent VM: deletion and snapshot changes require libvirt.",
                "\nVM persistente: eliminazione e modifiche snapshot richiedono libvirt.",
            ));
        } else {
            keys.push_str(if snapshot_supported(vm, &tab.inventory.images) {
                tr(
                    lang,
                    "\nL list snapshots • C create offline snapshot",
                    "\nL elenca snapshot • C crea snapshot offline",
                )
            } else {
                tr(
                    lang,
                    "\nSnapshots require stopped QEMU (legacy or supported Linux UEFI)",
                    "\nSnapshot: serve QEMU spenta (legacy o Linux UEFI supportata)",
                )
            });
        }
        keys
    } else if tab.selected < tab.inventory.instances.len() + tab.inventory.images.len() {
        tr(
            lang,
            "N create and start from approved base (default resources)",
            "N crea e avvia dalla base approvata (risorse predefinite)",
        )
        .to_owned()
    } else if tab.len() > 0
        && tab
            .inventory
            .snapshots
            .as_ref()
            .is_some_and(|(id, _)| id.starts_with("libvirt-"))
    {
        tr(
            lang,
            "Existing libvirt snapshot (read-only)",
            "Snapshot libvirt esistente (sola lettura)",
        )
        .to_owned()
    } else if tab.len() > 0 {
        tr(
            lang,
            "A restore • D delete snapshot",
            "A ripristina • D elimina snapshot",
        )
        .to_owned()
    } else {
        tr(
            lang,
            "No inventory entries. R refresh.",
            "Inventario vuoto. R aggiorna.",
        )
        .to_owned()
    };
    if !tab.busy
        && !tab.editing()
        && let Some((id, names)) = &tab.inventory.snapshots
        && names.is_empty()
    {
        detail.push_str(&format!(
            "\n{}: {id}",
            tr(lang, "No snapshots", "Nessuno snapshot")
        ));
    }
    if !mutation_allowed(server) {
        detail.push_str(tr(
            lang,
            "\nStop MCP before changing VMs.",
            "\nArresta MCP prima di modificare le VM.",
        ));
    }
    if let Some(error) = &tab.error {
        detail = match error.as_str() {
            "disabled" => tr(
                lang,
                "VMs disabled in saved settings.",
                "VM disabilitate nelle impostazioni salvate.",
            ),
            "locked" => tr(
                lang,
                "Stop MCP before changing VMs.",
                "Arresta MCP prima di modificare le VM.",
            ),
            "unsupported" => tr(
                lang,
                "Unsupported VM operation for this backend or state.",
                "Operazione VM non supportata per backend o stato.",
            ),
            "busy" => tr(
                lang,
                "VM busy or resource limit reached. Refresh.",
                "VM occupata o limite risorse raggiunto. Aggiorna.",
            ),
            "timeout" => tr(
                lang,
                "VM operation timed out. Refresh.",
                "Operazione VM scaduta. Aggiorna.",
            ),
            "home" => tr(
                lang,
                "VM home unavailable or locked. Check settings.",
                "Directory VM non disponibile o bloccata. Controlla impostazioni.",
            ),
            _ => tr(
                lang,
                "VM operation failed. Refresh and check hypervisor.",
                "Operazione VM fallita. Aggiorna e controlla hypervisor.",
            ),
        }
        .to_owned();
    }
    frame.render_widget(Paragraph::new(detail).wrap(Wrap { trim: false }), slots[1]);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_stopped_server_permits_mutation() {
        for server in [
            ServerState::Starting,
            ServerState::Running,
            ServerState::Stopping,
            ServerState::Failed,
        ] {
            assert!(!mutation_allowed(server));
            let mut tab = VmTab::default();
            let config = LocalSettings {
                vm_enabled: true,
                ..Default::default()
            };
            assert!(
                tab.request(&config, server, Action::Delete("vm-test".into()))
                    .is_none()
            );
            assert!(!tab.busy);
            assert!(tab.request(&config, server, Action::Refresh).is_some());
        }
    }
    #[test]
    fn persistent_guests_cannot_be_destroyed_or_reverted_from_tab() {
        let config = LocalSettings {
            vm_enabled: true,
            ..Default::default()
        };
        let id = "libvirt-12345678-1234-1234-1234-123456789abc".to_owned();
        let mut tab = VmTab::default();
        tab.inventory.instances.push(VmInstance {
            id: id.clone(),
            image: "persistent".into(),
            backend: VmBackend::Qemu,
            state: VmState::Stopped,
            cpus: 2,
            memory_mb: 4096,
            installer_iso: None,
            qemu_pid: None,
            qemu_start_ticks: None,
        });
        for key in ['d', 'f', 'c'] {
            assert!(
                tab.key(KeyCode::Char(key), &config, ServerState::Stopped)
                    .is_none()
            );
            assert!(tab.pending.is_none());
            assert!(!tab.busy);
        }
        tab.inventory.snapshots = Some((id, vec!["baseline".into()]));
        tab.selected = 1;
        for key in ['a', 'd'] {
            assert!(
                tab.key(KeyCode::Char(key), &config, ServerState::Stopped)
                    .is_none()
            );
            assert!(tab.pending.is_none());
        }
        tab.selected = 0;
        assert!(
            tab.key(KeyCode::Char('l'), &config, ServerState::Running)
                .is_some()
        );
    }

    #[test]
    fn destructive_confirmation_rechecks_server() {
        let mut tab = VmTab {
            pending: Some(Action::Delete("vm-test".into())),
            ..Default::default()
        };
        let config = LocalSettings {
            vm_enabled: true,
            ..Default::default()
        };
        assert!(
            tab.key(KeyCode::Char('y'), &config, ServerState::Running)
                .is_none()
        );
        assert!(!tab.busy);
        assert!(tab.pending.is_none());
    }
}
