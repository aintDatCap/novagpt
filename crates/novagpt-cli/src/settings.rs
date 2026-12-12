use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const LIMIT: u64 = 128 * 1024;
fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}
fn real_dir(path: &Path) -> io::Result<()> {
    let m = fs::symlink_metadata(path)?;
    if m.file_type().is_symlink() || !m.is_dir() {
        return Err(invalid("redirected or invalid configuration directory"));
    }
    Ok(())
}
fn read_limited(path: &Path) -> io::Result<Vec<u8>> {
    let m = fs::symlink_metadata(path)?;
    if m.file_type().is_symlink() || !m.is_file() || m.len() > LIMIT {
        return Err(invalid("unsafe or oversized configuration input"));
    }
    let mut result = Vec::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut result)?;
    if result.len() as u64 > LIMIT {
        return Err(invalid("oversized configuration input"));
    }
    Ok(result)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LocalSettings {
    pub version: u8,
    pub language: crate::i18n::LanguageChoice,
    pub port: u16,
    pub allowed_roots: Vec<PathBuf>,
    pub vm_enabled: bool,
    /// Optional override of the private, per-user VM store.
    pub vm_home: Option<PathBuf>,
    pub browser_enabled: bool,
    /// Bounded browser worker admission and ordinary queued assignments.
    pub subagent_max_active: usize,
    pub subagent_max_queued: usize,
    pub chrome_executable: Option<PathBuf>,
    pub auto_start_mcp: bool,
    /// Opt-in metadata-only tool usage profiler (never records prompts or results).
    pub usage_profiler_enabled: bool,
    pub ngrok_enabled: bool,
    pub ngrok_domain: Option<String>,
    /// Optional ChatGPT project URL override. When absent, the browser finds
    /// or creates the NovaGPT - subagents project before opening a new worker.
    pub chatgpt_project_url: Option<String>,
    /// Preserve options introduced by newer releases when an older NovaGPT
    /// loads and saves the same per-user configuration file.
    #[serde(flatten)]
    pub(crate) unknown_fields: BTreeMap<String, serde_json::Value>,
}
impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            version: 1,
            language: crate::i18n::LanguageChoice::default(),
            port: 8787,
            allowed_roots: Vec::new(),
            vm_enabled: false,
            vm_home: None,
            browser_enabled: false,
            subagent_max_active: 6,
            subagent_max_queued: 6,
            chrome_executable: None,
            auto_start_mcp: false,
            usage_profiler_enabled: false,
            ngrok_enabled: false,
            ngrok_domain: None,
            chatgpt_project_url: None,
            unknown_fields: BTreeMap::new(),
        }
    }
}
pub fn local_dir(root: &Path) -> PathBuf {
    root.join(".novagpt")
}
/// One configuration for the signed-in OS user, independent of --root.
pub fn global_dir() -> io::Result<PathBuf> {
    crate::token::app_state_dir()
}

pub fn config_path() -> io::Result<PathBuf> {
    Ok(global_dir()?.join("config.json"))
}

/// Isolated state-root helpers keep tests away from the machine's real profile.
fn load_from(dir: &Path) -> io::Result<LocalSettings> {
    if !dir.exists() {
        return Ok(LocalSettings::default());
    }
    real_dir(dir)?;
    let file = dir.join("config.json");
    match fs::symlink_metadata(&file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(LocalSettings::default());
        }
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let mut cfg: LocalSettings = serde_json::from_slice(&read_limited(&file)?)?;
    // Missing optional roots never authorize access or block startup.
    cfg.prune_missing_roots()?;
    cfg.validate()?;
    Ok(cfg)
}

#[cfg(test)]
pub(crate) fn load_from_for_test(dir: &Path) -> io::Result<LocalSettings> {
    load_from(dir)
}
#[cfg(test)]
pub(crate) fn save_to_for_test(settings: &LocalSettings, base: &Path) -> io::Result<PathBuf> {
    save_to(settings, base)
}

/// Store only in the private user profile, atomically replacing the file.
fn save_to(settings: &LocalSettings, dir: &Path) -> io::Result<PathBuf> {
    settings.validate()?;
    let parent = dir
        .parent()
        .ok_or_else(|| invalid("missing user state directory"))?;
    fs::create_dir_all(parent)?;
    if dir.exists() {
        real_dir(dir)?;
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            match fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => real_dir(dir)?,
                Err(e) => return Err(e),
            }
        }
        #[cfg(not(unix))]
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => real_dir(dir)?,
            Err(e) => return Err(e),
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
            return Err(invalid("global settings directory is not private"));
        }
    }
    let file = dir.join("config.json");
    match fs::symlink_metadata(&file) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(invalid("unsafe settings target"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let bytes = serde_json::to_vec_pretty(settings)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid("settings too large"));
    }
    let temporary = dir.join(format!(".config-{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> io::Result<()> {
        let mut f = options.open(&temporary)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        // Fail closed if the destination was redirected during the write.
        match fs::symlink_metadata(&file) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(invalid("unsafe settings target"));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        fs::rename(&temporary, &file)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result?;
    Ok(file)
}
impl LocalSettings {
    pub fn vm_directory(&self) -> io::Result<PathBuf> {
        match &self.vm_home {
            Some(path) => Ok(path.clone()),
            None => Ok(global_dir()?.join("vm-store")),
        }
    }
    pub(crate) fn prune_missing_roots(&mut self) -> io::Result<()> {
        if self.allowed_roots.len() > 16 {
            return Err(invalid("invalid allowed root count"));
        }
        let mut existing = Vec::with_capacity(self.allowed_roots.len());
        for path in &self.allowed_roots {
            if !path.is_absolute() {
                return Err(invalid("allowed root must be absolute"));
            }
            match fs::symlink_metadata(path) {
                Ok(_) => existing.push(path.clone()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let skipped = self.allowed_roots.len() - existing.len();
        if skipped > 0 {
            eprintln!(
                "Warning: ignored {skipped} missing saved allowed root(s); update saved settings to remove them permanently."
            );
        }
        self.allowed_roots = existing;
        Ok(())
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.version != 1 || self.port == 0 || self.allowed_roots.len() > 16 {
            return Err(invalid("invalid version, port or allowed root count"));
        }
        if !(1..=novagpt_agents::MAX_CONCURRENT_AGENTS).contains(&self.subagent_max_active)
            || self.subagent_max_queued > novagpt_agents::MAX_QUEUED_AGENTS
        {
            return Err(invalid("invalid subagent concurrency or queue limit"));
        }
        for path in &self.allowed_roots {
            if !path.is_absolute() || !path.is_dir() {
                return Err(invalid(
                    "allowed root must be an existing absolute directory",
                ));
            }
        }
        if self.vm_home.as_ref().is_some_and(|path| {
            !path.is_absolute()
                || path
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
        }) {
            return Err(invalid(
                "VM home must be an absolute path without parent traversal",
            ));
        }
        if self
            .ngrok_domain
            .as_deref()
            .is_some_and(|host| !crate::tunnel::valid_domain(host))
        {
            return Err(invalid("invalid ngrok hostname"));
        }
        if self
            .chatgpt_project_url
            .as_deref()
            .is_some_and(|url| novagpt_browser::project::project_url(url).is_none())
        {
            return Err(invalid("invalid ChatGPT project URL"));
        }
        if self.browser_enabled
            && crate::server_runtime::discover_chrome(None, self.chrome_executable.as_deref())
                .is_err()
        {
            return Err(invalid(
                "browser requires an installed Chrome executable or valid override",
            ));
        }
        Ok(())
    }
    pub fn load() -> io::Result<Self> {
        load_from(&global_dir()?)
    }

    pub fn save(&self) -> io::Result<PathBuf> {
        save_to(self, &global_dir()?)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_settings_do_not_implicitly_start_an_http_server() {
        let config: LocalSettings =
            serde_json::from_str(r#"{"version":1,"port":8787,"ngrok_enabled":true}"#).unwrap();
        assert!(!config.auto_start_mcp);
        assert_eq!(config.language, crate::i18n::LanguageChoice::Auto);
    }

    #[test]
    fn newer_settings_survive_load_modify_save() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let future = serde_json::json!({
            "version": 1,
            "port": 8787,
            "chatgpt_project_url": "https://chatgpt.com/g/g-p-abc123/project",
            "future_option": {"enabled": true, "limits": [1, 2, 3]},
            "future_flag": false
        });
        fs::write(dir.path().join("config.json"), future.to_string()).unwrap();

        let mut settings = load_from(dir.path()).unwrap();
        assert_eq!(
            settings.chatgpt_project_url.as_deref(),
            Some("https://chatgpt.com/g/g-p-abc123/project")
        );
        assert_eq!(
            settings.unknown_fields["future_option"],
            future["future_option"]
        );
        settings.port = 9000;
        save_to(&settings, dir.path()).unwrap();

        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("config.json")).unwrap()).unwrap();
        assert_eq!(saved["future_option"], future["future_option"]);
        assert_eq!(saved["future_flag"], future["future_flag"]);
        assert_eq!(saved["chatgpt_project_url"], future["chatgpt_project_url"]);
        assert_eq!(saved["port"], 9000);
        assert_eq!(load_from(dir.path()).unwrap(), settings);
    }

    #[test]
    fn unknown_settings_do_not_hide_invalid_known_fields() {
        assert!(
            serde_json::from_str::<LocalSettings>(r#"{"port":"not a number","future_field":true}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<LocalSettings>(r#"{"version":2,"future_field":true}"#)
                .unwrap()
                .validate()
                .is_err()
        );
    }

    #[test]
    fn settings_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut cfg = LocalSettings {
            port: 9988,
            ngrok_enabled: true,
            ngrok_domain: None,
            ..LocalSettings::default()
        };
        save_to(&cfg, dir.path()).unwrap();
        assert_eq!(load_from(dir.path()).unwrap(), cfg);
        cfg.port = 9989;
        save_to(&cfg, dir.path()).unwrap();
        assert_eq!(load_from(dir.path()).unwrap(), cfg);
    }
    #[test]
    fn configured_vm_home_persists_and_rejects_relative_paths() {
        let config_dir = tempfile::tempdir().expect("config");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(config_dir.path(), fs::Permissions::from_mode(0o700))
                .expect("private config directory");
        }
        let store = tempfile::tempdir().expect("VM store");
        let mut saved = LocalSettings {
            vm_enabled: true,
            vm_home: Some(store.path().to_path_buf()),
            ..LocalSettings::default()
        };
        saved.validate().expect("valid absolute VM home");
        save_to(&saved, config_dir.path()).expect("save");
        assert_eq!(
            load_from(config_dir.path()).expect("load").vm_home,
            saved.vm_home
        );
        saved.vm_home = Some(PathBuf::from("relative/vms"));
        assert!(saved.validate().is_err());
    }

    #[test]
    fn default_vm_home_is_private_per_user_and_overridable() {
        let mut settings = LocalSettings::default();
        assert_eq!(
            settings.vm_directory().unwrap(),
            global_dir().unwrap().join("vm-store")
        );
        assert!(!settings.vm_enabled);
        let store = tempfile::tempdir().unwrap();
        settings.vm_home = Some(store.path().to_path_buf());
        assert_eq!(settings.vm_directory().unwrap(), store.path());
        settings.vm_home = None;
        assert_eq!(
            settings.vm_directory().unwrap(),
            global_dir().unwrap().join("vm-store")
        );
    }

    #[cfg(unix)]
    #[test]
    fn global_settings_save_rejects_nonprivate_directory() {
        use std::os::unix::fs::PermissionsExt;

        let config_dir = tempfile::tempdir().expect("config");
        fs::set_permissions(config_dir.path(), fs::Permissions::from_mode(0o755))
            .expect("make config directory shared");
        let error = save_to(&LocalSettings::default(), config_dir.path())
            .expect_err("shared config directory must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!config_dir.path().join("config.json").exists());
    }

    #[test]
    fn deleted_optional_root_does_not_prevent_startup_or_change_disk() {
        let config = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(config.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let valid = tempfile::tempdir().unwrap();
        let deleted = tempfile::tempdir().unwrap();
        let missing = deleted.path().to_path_buf();
        let original = LocalSettings {
            allowed_roots: vec![valid.path().to_path_buf(), missing.clone()],
            ..Default::default()
        };
        let file = save_to(&original, config.path()).unwrap();
        deleted.close().unwrap();
        let bytes = fs::read(&file).unwrap();
        let loaded = load_from(config.path()).unwrap();
        assert_eq!(loaded.allowed_roots, vec![valid.path().to_path_buf()]);
        assert_eq!(fs::read(&file).unwrap(), bytes);
        assert!(original.validate().is_err());
        let registry =
            novagpt_core::WorkspaceRegistry::new(config.path(), &loaded.allowed_roots).unwrap();
        assert!(registry.open_workspace(valid.path()).is_ok());
        fs::create_dir(&missing).unwrap();
        assert!(registry.open_workspace(&missing).is_err());
        fs::remove_dir(&missing).unwrap();
    }

    #[test]
    fn invalid_saved_roots_are_not_silently_accepted() {
        let config = tempfile::tempdir().unwrap();
        let file = config.path().join("not-a-directory");
        fs::write(&file, "").unwrap();
        for path in [PathBuf::from("relative"), file] {
            let settings = LocalSettings {
                allowed_roots: vec![path],
                ..Default::default()
            };
            fs::write(
                config.path().join("config.json"),
                serde_json::to_vec(&settings).unwrap(),
            )
            .unwrap();
            assert!(load_from(config.path()).is_err());
        }
    }

    #[test]
    fn bad_settings_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = LocalSettings {
            browser_enabled: true,
            chrome_executable: Some(dir.path().join("missing-chrome")),
            ..LocalSettings::default()
        };
        assert!(cfg.validate().is_err());
    }
}
