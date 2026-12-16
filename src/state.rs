use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub fn validate_session_name(raw: &str) -> Result<&str> {
    if raw.is_empty()
        || raw.len() > 128
        || raw == "."
        || raw == ".."
        || raw.contains("..")
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!(
            "Invalid session name {raw:?}: use 1..=128 ASCII letters, digits, '.', '-', or '_' (no '..' or path separators)."
        );
    }
    let stem = raw.split('.').next().unwrap_or(raw);
    if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        bail!("Invalid session name {raw:?}: reserved Windows device name.");
    }
    Ok(raw)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub name: String,
    pub token: String,
    pub url: String,
    pub endpoint: String,
    #[serde(default)]
    pub token_expires_at: Option<DateTime<Utc>>,
    #[serde(default = "default_variant")]
    pub variant: String,
    #[serde(default = "default_accelerator")]
    pub accelerator: String,
    #[serde(default = "default_shape")]
    pub machine_shape: String,
    #[serde(default)]
    pub kernel_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub last_execution: Option<(String, Option<String>, String)>,
    #[serde(default)]
    pub running: Option<String>,
}

fn default_variant() -> String {
    "DEFAULT".to_string()
}
fn default_accelerator() -> String {
    "NONE".to_string()
}
fn default_shape() -> String {
    "STANDARD".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateNotice {
    pub affects: String,
    pub message: String,
}

pub const DEFAULT_GITHUB_UPDATE_URL: &str =
    "https://api.github.com/repos/dedsecorg/colab-cli-rs/releases/latest";
const LEGACY_PYPI_UPDATE_URL: &str = "https://pypi.org/pypi/google-colab-cli/json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_update_url")]
    pub update_url: String,
    #[serde(default = "default_notices_url")]
    pub notices_url: String,
    #[serde(default)]
    pub last_check: Option<DateTime<Utc>>,
    #[serde(default = "default_true")]
    pub enable_update_check: bool,
    #[serde(default)]
    pub auto_update: bool,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_cleanup_exe: Option<String>,
    #[serde(default)]
    pub update_notices: Vec<UpdateNotice>,
    #[serde(default)]
    pub use_public_api: bool,
    #[serde(default)]
    pub public_api_supported: Option<bool>,
    #[serde(default)]
    pub tunnel_api_supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_web: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad_autowarm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_pad_auto: Option<bool>,
    #[serde(default)]
    pub chat_win_exec: Option<bool>,
    #[serde(default)]
    pub chat_emoji: Option<bool>,
    #[serde(default)]
    pub chat_tool_hops: Option<usize>,
    #[serde(default)]
    pub chat_win_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_dev_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_dev_root: Option<bool>,
}

fn default_update_url() -> String {
    DEFAULT_GITHUB_UPDATE_URL.to_string()
}
fn default_notices_url() -> String {
    "https://raw.githubusercontent.com/googlecolab/google-colab-cli/refs/tags/notices/notices.json"
        .to_string()
}
fn default_true() -> bool {
    true
}

impl Settings {
    pub fn normalize(&mut self) {
        let trimmed = self.update_url.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(LEGACY_PYPI_UPDATE_URL) {
            self.update_url = DEFAULT_GITHUB_UPDATE_URL.to_string();
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            update_url: default_update_url(),
            notices_url: default_notices_url(),
            last_check: None,
            enable_update_check: true,
            auto_update: false,
            latest_version: None,
            pending_cleanup_exe: None,
            update_notices: Vec::new(),
            use_public_api: false,
            public_api_supported: None,
            tunnel_api_supported: None,
            chat_thinking: None,
            chat_web: None,
            pad_autowarm: None,
            chat_pad_auto: None,
            chat_win_exec: None,
            chat_emoji: None,
            chat_tool_hops: None,
            chat_win_timeout_secs: None,
            chat_dev_mode: None,
            chat_dev_root: None,
        }
    }
}

/// Resolves `~/.config/colab-cli` (`%USERPROFILE%\.config\colab-cli` on Windows)
/// to match the exact path structure expected by official `colab-cli` & agent tools.
pub fn default_colab_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not determine user home directory")?;
    let dir = home.join(".config").join("colab-cli");
    if !dir.exists() {
        fs::create_dir_all(&dir)?;
    }
    Ok(dir)
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

struct LockedFile {
    path: PathBuf,
    lock_path: PathBuf,
}

impl LockedFile {
    fn new(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock_path = PathBuf::from(format!("{}.lock", path.display()));
        Ok(Self { path, lock_path })
    }

    fn read_locked(&self) -> Result<Option<String>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.lock_path)?;
        lock_file.lock_shared()?;
        let mut f = File::open(&self.path)?;
        let mut buf = String::new();
        f.read_to_string(&mut buf)?;
        let _ = lock_file.unlock();
        Ok(Some(buf))
    }

    fn update_locked<F>(&self, f_mut: F) -> Result<()>
    where
        F: FnOnce(Option<&str>) -> Result<String>,
    {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.lock_path)?;
        lock_file.lock_exclusive()?;

        let existing = match fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                let _ = lock_file.unlock();
                return Err(e.into());
            }
        };
        let input = if existing.trim().is_empty() {
            None
        } else {
            Some(existing.as_str())
        };

        let updated = match f_mut(input) {
            Ok(s) => s,
            Err(e) => {
                let _ = lock_file.unlock();
                return Err(e);
            }
        };

        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(parent)
            .context("Failed creating temporary state file")?;
        if let Err(e) = tmp
            .write_all(updated.as_bytes())
            .and_then(|()| tmp.flush())
            .and_then(|()| tmp.as_file().sync_all())
        {
            let _ = lock_file.unlock();
            return Err(e.into());
        }

        let persist_res = tmp.persist(&self.path);
        let _ = lock_file.unlock();
        persist_res.map(|_| ()).map_err(|e| {
            anyhow::anyhow!(
                "Failed atomically persisting '{}': {}",
                self.path.display(),
                e.error
            )
        })
    }

    fn parse_or_backup_corrupt<T: DeserializeOwned + Default>(&self, raw: Option<&str>) -> T {
        let Some(text) = raw.filter(|s| !s.trim().is_empty()) else {
            return T::default();
        };
        match serde_json::from_str::<T>(text) {
            Ok(val) => val,
            Err(err) => {
                let backup = PathBuf::from(format!("{}.corrupt.bak", self.path.display()));
                let _ = fs::write(&backup, text.as_bytes());
                eprintln!(
                    "[colab] Warning: Corrupt JSON in '{}' ({err}); backed up to '{}' and reset.",
                    self.path.display(),
                    backup.display()
                );
                T::default()
            }
        }
    }
}

pub struct StateStore {
    inner: LockedFile,
}

impl StateStore {
    pub fn new(override_path: Option<&Path>) -> Result<Self> {
        let path = match override_path {
            Some(p) => p.to_path_buf(),
            None => default_colab_dir()?.join("sessions.json"),
        };
        Ok(Self {
            inner: LockedFile::new(path)?,
        })
    }

    pub fn list(&self) -> HashMap<String, SessionState> {
        self.inner
            .read_locked()
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn get(&self, name: &str) -> Option<SessionState> {
        self.list().remove(name)
    }

    pub fn add(&self, state: &SessionState) -> Result<()> {
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            map.insert(state.name.clone(), state.clone());
            Ok(serde_json::to_string_pretty(&map)?)
        })
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            map.remove(name);
            Ok(serde_json::to_string_pretty(&map)?)
        })
    }

    pub fn clear_running(&self, name: &str) {
        let _ = self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            if let Some(entry) = map.get_mut(name) {
                entry.running = None;
            }
            Ok(serde_json::to_string_pretty(&map)?)
        });
    }
}

pub struct SettingsStore {
    inner: LockedFile,
}

impl SettingsStore {
    pub fn new() -> Result<Self> {
        let path = default_colab_dir()?.join("settings.json");
        Self::with_path(path)
    }

    pub fn with_path(path: PathBuf) -> Result<Self> {
        Ok(Self {
            inner: LockedFile::new(path)?,
        })
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn load(&self) -> Settings {
        let mut settings: Settings = self
            .inner
            .read_locked()
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        settings.normalize();
        settings
    }

    #[allow(dead_code)]
    pub fn save(&self, settings: &Settings) -> Result<()> {
        let mut clean = settings.clone();
        clean.normalize();
        self.inner
            .update_locked(|_| Ok(serde_json::to_string_pretty(&clean)?))
    }

    pub fn update<F>(&self, f: F) -> Result<Settings>
    where
        F: FnOnce(&mut Settings) -> Result<()>,
    {
        let mut out = Settings::default();
        self.inner.update_locked(|raw| {
            let mut settings: Settings = self.inner.parse_or_backup_corrupt(raw);
            settings.normalize();
            f(&mut settings)?;
            settings.normalize();
            out = settings.clone();
            Ok(serde_json::to_string_pretty(&settings)?)
        })?;
        Ok(out)
    }

    pub fn try_acquire_update_lock(&self) -> Option<File> {
        let parent = self.inner.path.parent().unwrap_or_else(|| Path::new("."));
        let _ = fs::create_dir_all(parent);
        let lock_path = parent.join("self-update.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .ok()?;
        file.try_lock_exclusive().ok()?;
        Some(file)
    }
}

pub struct HistoryLogger {
    log_dir: PathBuf,
}

impl HistoryLogger {
    pub fn new() -> Result<Self> {
        let log_dir = default_colab_dir()?.join("history");
        if !log_dir.exists() {
            fs::create_dir_all(&log_dir)?;
        }
        Ok(Self { log_dir })
    }

    fn log_path(&self, session_name: &str) -> Result<PathBuf> {
        let clean = validate_session_name(session_name)?;
        Ok(self.log_dir.join(format!("{clean}.jsonl")))
    }

    pub fn log_event(&self, session_name: &str, event_type: &str, data: Value) {
        let Ok(path) = self.log_path(session_name) else {
            return;
        };
        let mut obj = match data {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        obj.insert(
            "timestamp".to_string(),
            Value::String(Utc::now().to_rfc3339()),
        );
        obj.insert(
            "event_type".to_string(),
            Value::String(event_type.to_string()),
        );
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            if let Ok(line) = serde_json::to_string(&Value::Object(obj)) {
                let _ = writeln!(f, "{line}");
            }
        }
    }

    pub fn list_sessions(&self) -> Vec<String> {
        self.list_sessions_checked().unwrap_or_default()
    }

    pub fn list_sessions_checked(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.log_dir)? {
            let entry = entry?;
            if let Some(name) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".jsonl"))
            {
                if entry.path().is_file() {
                    names.push(name.to_owned());
                }
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn has_history(&self, session_name: &str) -> Result<bool> {
        self.log_path(session_name)?
            .try_exists()
            .context("Could not check session history")
    }

    pub fn read_history(&self, session_name: &str) -> Result<Vec<Value>> {
        let path = self.log_path(session_name)?;
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Could not read history '{}'", path.display()))
            }
        };
        Ok(raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_session_name_blocks_path_traversal_and_accepts_safe_ids() {
        for valid in [
            "coder-lab",
            "run-a1b2c3",
            "vm_01.gpu",
            "test-550e8400-e29b-41d4-a716-446655440000",
        ] {
            assert_eq!(validate_session_name(valid).unwrap(), valid);
        }
        for bad in [
            "",
            ".",
            "..",
            "../evil",
            "..\\evil",
            "a/b",
            "a\\b",
            "C:vm",
            "bad..name",
            "bad name",
        ] {
            assert!(validate_session_name(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn atomic_state_and_settings_stores_preserve_backups_on_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join("settings.json");
        fs::write(&settings_path, "{ broken json ").unwrap();

        let store = SettingsStore::with_path(settings_path.clone()).unwrap();
        let updated = store
            .update(|s| {
                s.auto_update = true;
                Ok(())
            })
            .unwrap();
        assert!(updated.auto_update);
        assert!(dir.path().join("settings.json.corrupt.bak").is_file());

        let guard1 = store.try_acquire_update_lock();
        assert!(guard1.is_some());
        assert!(store.try_acquire_update_lock().is_none());
        drop(guard1);
        assert!(store.try_acquire_update_lock().is_some());
    }
}
