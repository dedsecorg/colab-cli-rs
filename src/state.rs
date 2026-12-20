use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const DEFAULT_USER_ID: &str = "default";
const DPAPI_TOKEN_PREFIX: &str = "dpapi:v1:";
#[cfg(windows)]
const DPAPI_TOKEN_ENTROPY: &[u8] = b"colab-cli:session-proxy-token:v1";

pub fn validate_user_alias(raw: &str) -> Result<String> {
    let clean = raw.trim().to_ascii_lowercase();
    let first_ok = clean
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    if clean.is_empty()
        || clean.len() > 64
        || !first_ok
        || clean.ends_with('.')
        || clean.contains("..")
        || matches!(clean.as_str(), "all" | "*")
        || !clean
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!(
            "Invalid user alias {raw:?}: use 1..=64 ASCII letters, digits, '.', '-', or '_' (starting with a letter/digit, not 'all')."
        );
    }
    Ok(clean)
}

pub fn validate_secret_key(raw: &str) -> Result<&str> {
    let first_ok = raw
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if raw.is_empty()
        || raw.len() > 128
        || raw != raw.trim()
        || !first_ok
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        bail!(
            "Invalid secret key {raw:?}: use 1..=128 ASCII letters, digits, '_', '-', or '.' starting with a letter or '_'."
        );
    }
    Ok(raw)
}

#[cfg(windows)]
fn dpapi_protect(plaintext: &[u8]) -> Option<Vec<u8>> {
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }
    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut core::ffi::c_void,
            p_prompt_struct: *mut core::ffi::c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    let mut in_copy = plaintext.to_vec();
    let mut ent_copy = DPAPI_TOKEN_ENTROPY.to_vec();
    let in_blob = DataBlob {
        cb_data: in_copy.len() as u32,
        pb_data: in_copy.as_mut_ptr(),
    };
    let ent_blob = DataBlob {
        cb_data: ent_copy.len() as u32,
        pb_data: ent_copy.as_mut_ptr(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            std::ptr::null(),
            &ent_blob,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pb_data.is_null() {
        return None;
    }
    let out =
        unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) }.to_vec();
    unsafe {
        LocalFree(out_blob.pb_data as *mut core::ffi::c_void);
    }
    Some(out)
}

#[cfg(windows)]
fn dpapi_unprotect(sealed: &[u8]) -> Option<Vec<u8>> {
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }
    #[link(name = "crypt32")]
    extern "system" {
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut core::ffi::c_void,
            p_prompt_struct: *mut core::ffi::c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    let mut in_copy = sealed.to_vec();
    let mut ent_copy = DPAPI_TOKEN_ENTROPY.to_vec();
    let in_blob = DataBlob {
        cb_data: in_copy.len() as u32,
        pb_data: in_copy.as_mut_ptr(),
    };
    let ent_blob = DataBlob {
        cb_data: ent_copy.len() as u32,
        pb_data: ent_copy.as_mut_ptr(),
    };
    let mut out_blob = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            std::ptr::null_mut(),
            &ent_blob,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return None;
    }
    let out = if out_blob.pb_data.is_null() || out_blob.cb_data == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) }.to_vec()
    };
    if !out_blob.pb_data.is_null() {
        unsafe {
            LocalFree(out_blob.pb_data as *mut core::ffi::c_void);
        }
    }
    Some(out)
}

pub fn seal_session_token(plain: &str) -> String {
    if plain.is_empty() || plain.starts_with(DPAPI_TOKEN_PREFIX) {
        return plain.to_string();
    }
    #[cfg(windows)]
    if let Some(sealed) = dpapi_protect(plain.as_bytes()) {
        return format!("{DPAPI_TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(sealed));
    }
    plain.to_string()
}

pub fn unseal_session_token(stored: &str) -> String {
    if stored.is_empty() {
        return String::new();
    }
    if let Some(b64) = stored.strip_prefix(DPAPI_TOKEN_PREFIX) {
        #[cfg(windows)]
        {
            return URL_SAFE_NO_PAD
                .decode(b64)
                .ok()
                .and_then(|raw| dpapi_unprotect(&raw))
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default();
        }
        #[cfg(not(windows))]
        {
            let _ = b64;
            return String::new();
        }
    }
    stored.to_string()
}

fn serialize_session_token<S: Serializer>(
    token: &str,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(&seal_session_token(token))
}

fn deserialize_session_token<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    let raw = String::deserialize(deserializer)?;
    Ok(unseal_session_token(&raw))
}

pub fn validate_session_name(raw: &str) -> Result<&str> {
    if raw.is_empty()
        || raw.len() > 128
        || raw == "."
        || raw == ".."
        || raw.starts_with('.')
        || raw.ends_with('.')
        || raw.contains("..")
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!(
            "Invalid session name {raw:?}: use 1..=128 ASCII letters, digits, '.', '-', or '_' (no leading/trailing '.', '..', or path separators)."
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
    #[serde(
        serialize_with = "serialize_session_token",
        deserialize_with = "deserialize_session_token"
    )]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl SessionState {
    pub fn effective_account(&self) -> &str {
        self.account
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_USER_ID)
    }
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

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_api_supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_api_supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_login_at: Option<DateTime<Utc>>,
}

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
    pub preferred_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_project: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, AccountMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub global_secret_keys: Vec<String>,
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
        self.preferred_user = self
            .preferred_user
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        self.last_user = self
            .last_user
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        self.quota_project = self
            .quota_project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.global_secret_keys.retain(|k| !k.trim().is_empty());
        self.global_secret_keys.sort();
        self.global_secret_keys.dedup();

        let mut normalized_accounts = BTreeMap::new();
        for (k, mut meta) in std::mem::take(&mut self.accounts) {
            let alias = k.trim().to_ascii_lowercase();
            if alias.is_empty() {
                continue;
            }
            meta.email = meta
                .email
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            meta.quota_project = meta
                .quota_project
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            meta.secret_keys.retain(|sk| !sk.trim().is_empty());
            meta.secret_keys.sort();
            meta.secret_keys.dedup();
            normalized_accounts.insert(alias, meta);
        }
        self.accounts = normalized_accounts;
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
            preferred_user: None,
            last_user: None,
            quota_project: None,
            accounts: BTreeMap::new(),
            global_secret_keys: Vec::new(),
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

pub(crate) fn is_transient_windows_fs_error(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

pub fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

fn read_text_with_sharing_retry(path: &Path) -> std::io::Result<Option<String>> {
    let delays = [10u64, 25, 60, 0];
    let mut last_err = None;
    for delay_ms in delays {
        match File::open(path) {
            Ok(mut f) => {
                let mut buf = String::new();
                return match f.read_to_string(&mut buf) {
                    Ok(_) => {
                        if buf.starts_with('\u{feff}') {
                            buf.drain(..'\u{feff}'.len_utf8());
                        }
                        Ok(Some(buf))
                    }
                    Err(e) if delay_ms > 0 && is_transient_windows_fs_error(&e) => {
                        last_err = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                        continue;
                    }
                    Err(e) => Err(e),
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) if delay_ms > 0 && is_transient_windows_fs_error(&e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("transient read retry exhausted")))
}

struct FileLockGuard {
    file: File,
}

impl FileLockGuard {
    fn open_lock_file(lock_path: &Path) -> Result<File> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let delays = [10u64, 25, 60, 0];
        let mut last_err = None;
        for delay_ms in delays {
            match OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(lock_path)
            {
                Ok(f) => return Ok(f),
                Err(e) if delay_ms > 0 && is_transient_windows_fs_error(&e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(last_err
            .unwrap_or_else(|| std::io::Error::other("failed opening lock file"))
            .into())
    }

    fn acquire_shared(lock_path: &Path) -> Result<Self> {
        let file = Self::open_lock_file(lock_path)?;
        file.lock_shared()?;
        Ok(Self { file })
    }

    fn acquire_exclusive(lock_path: &Path) -> Result<Self> {
        let file = Self::open_lock_file(lock_path)?;
        file.lock_exclusive()?;
        Ok(Self { file })
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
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
        if !self.path.exists() && !self.lock_path.exists() {
            return Ok(None);
        }
        let _guard = FileLockGuard::acquire_shared(&self.lock_path)?;
        Ok(read_text_with_sharing_retry(&self.path)?)
    }

    fn update_locked<F>(&self, f_mut: F) -> Result<()>
    where
        F: FnOnce(Option<&str>) -> Result<String>,
    {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let _guard = FileLockGuard::acquire_exclusive(&self.lock_path)?;

        let existing = read_text_with_sharing_retry(&self.path)?.unwrap_or_default();
        let input = if existing.trim().is_empty() {
            None
        } else {
            Some(existing.as_str())
        };

        let updated = f_mut(input)?;

        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(parent)
            .context("Failed creating temporary state file")?;
        tmp.write_all(updated.as_bytes())
            .and_then(|()| tmp.flush())
            .and_then(|()| tmp.as_file().sync_all())?;

        let mut cur_tmp = tmp;
        let persist_res = 'retry: {
            let mut attempt_err = None;
            for delay_ms in [15u64, 35, 75, 140, 0] {
                match cur_tmp.persist(&self.path) {
                    Ok(file) => break 'retry Ok(file),
                    Err(e) if delay_ms > 0 && is_transient_windows_fs_error(&e.error) => {
                        cur_tmp = e.file;
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    }
                    Err(e) => {
                        attempt_err = Some(e.error);
                        break;
                    }
                }
            }
            Err(attempt_err.unwrap_or_else(|| std::io::Error::other("persist failed")))
        };
        persist_res.map(|_| ()).map_err(|err| {
            anyhow::anyhow!(
                "Failed atomically persisting '{}': {}",
                self.path.display(),
                err
            )
        })
    }

    fn parse_or_backup_corrupt<T: DeserializeOwned + Default>(&self, raw: Option<&str>) -> T {
        let Some(text) = raw.map(strip_utf8_bom).filter(|s| !s.trim().is_empty()) else {
            return T::default();
        };
        match serde_json::from_str::<T>(text) {
            Ok(val) => val,
            Err(err) => {
                let primary_backup = PathBuf::from(format!("{}.corrupt.bak", self.path.display()));
                let backup = if primary_backup.exists() {
                    PathBuf::from(format!(
                        "{}.corrupt.{}.bak",
                        self.path.display(),
                        Utc::now().timestamp_millis()
                    ))
                } else {
                    primary_backup
                };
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
        let Some(raw) = self
            .inner
            .read_locked()
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
        else {
            return HashMap::new();
        };
        match serde_json::from_str(&raw) {
            Ok(map) => map,
            Err(err) => {
                eprintln!(
                    "[colab] Warning: Could not parse '{}': {err}",
                    self.inner.path.display()
                );
                HashMap::new()
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<SessionState> {
        self.list().remove(name)
    }

    pub fn add(&self, state: &SessionState) -> Result<()> {
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            let mut merged = state.clone();
            if let Some(prev) = map.get(&state.name) {
                if prev.endpoint == state.endpoint
                    && !prev.token.is_empty()
                    && !state.token.is_empty()
                {
                    let prev_is_fresher = match (prev.token_expires_at, state.token_expires_at) {
                        (Some(p_exp), Some(n_exp)) => p_exp > n_exp,
                        (Some(_), None) => true,
                        _ => false,
                    };
                    if prev_is_fresher {
                        merged.token = prev.token.clone();
                        merged.url = prev.url.clone();
                        merged.token_expires_at = prev.token_expires_at;
                    }
                }
            }
            map.insert(state.name.clone(), merged);
            Ok(serde_json::to_string_pretty(&map)?)
        })
    }

    pub fn update_session<F>(&self, name: &str, f: F) -> Result<Option<SessionState>>
    where
        F: FnOnce(&mut SessionState),
    {
        let mut updated = None;
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            if let Some(entry) = map.get_mut(name) {
                f(entry);
                updated = Some(entry.clone());
            }
            Ok(serde_json::to_string_pretty(&map)?)
        })?;
        Ok(updated)
    }

    pub fn clear_all_proxy_tokens(&self) -> Result<usize> {
        let mut count = 0usize;
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            count = map.len();
            for entry in map.values_mut() {
                entry.token.clear();
                entry.token_expires_at = None;
            }
            Ok(serde_json::to_string_pretty(&map)?)
        })?;
        Ok(count)
    }

    pub fn clear_proxy_tokens_for_account(&self, account: &str) -> Result<usize> {
        let target = account.trim();
        let mut count = 0usize;
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            for entry in map.values_mut() {
                if entry.effective_account().eq_ignore_ascii_case(target) {
                    entry.token.clear();
                    entry.token_expires_at = None;
                    count += 1;
                }
            }
            Ok(serde_json::to_string_pretty(&map)?)
        })?;
        Ok(count)
    }

    pub fn remove_by_endpoint(&self, endpoint: &str) -> Result<usize> {
        let mut removed = 0usize;
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            let before = map.len();
            map.retain(|_, v| v.endpoint != endpoint);
            removed = before.saturating_sub(map.len());
            Ok(serde_json::to_string_pretty(&map)?)
        })?;
        Ok(removed)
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

    #[allow(dead_code)]
    pub fn reconcile_assignments(
        &self,
        remote_by_endpoint: &HashMap<&str, (String, String, DateTime<Utc>)>,
    ) -> Result<(HashMap<String, SessionState>, Vec<String>)> {
        let mut snapshot = HashMap::new();
        let mut pruned = Vec::new();
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            let names: Vec<String> = map.keys().cloned().collect();
            for name in names {
                let keep = map
                    .get(&name)
                    .and_then(|s| remote_by_endpoint.get(s.endpoint.as_str()))
                    .cloned();
                if let Some((token, url, expires_at)) = keep {
                    if let Some(entry) = map.get_mut(&name) {
                        entry.token = token;
                        entry.url = url;
                        entry.token_expires_at = Some(expires_at);
                    }
                } else {
                    map.remove(&name);
                    pruned.push(name);
                }
            }
            snapshot = map.clone();
            Ok(serde_json::to_string_pretty(&map)?)
        })?;
        Ok((snapshot, pruned))
    }

    pub fn reconcile_assignments_for_account(
        &self,
        account: &str,
        remote_by_endpoint: &HashMap<&str, (String, String, DateTime<Utc>)>,
    ) -> Result<(HashMap<String, SessionState>, Vec<String>)> {
        let target_acc = account.trim();
        let mut snapshot = HashMap::new();
        let mut pruned = Vec::new();
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            let names: Vec<String> = map.keys().cloned().collect();
            for name in names {
                let belongs = map
                    .get(&name)
                    .is_some_and(|s| s.effective_account().eq_ignore_ascii_case(target_acc));
                if !belongs {
                    continue;
                }
                let keep = map
                    .get(&name)
                    .and_then(|s| remote_by_endpoint.get(s.endpoint.as_str()))
                    .cloned();
                if let Some((token, url, expires_at)) = keep {
                    if let Some(entry) = map.get_mut(&name) {
                        entry.token = token;
                        entry.url = url;
                        entry.token_expires_at = Some(expires_at);
                    }
                } else {
                    map.remove(&name);
                    pruned.push(name);
                }
            }
            snapshot = map.clone();
            Ok(serde_json::to_string_pretty(&map)?)
        })?;
        Ok((snapshot, pruned))
    }

    pub fn refresh_session_credentials(
        &self,
        name: &str,
        expected_endpoint: &str,
        token: String,
        url: String,
        expires_at: DateTime<Utc>,
    ) -> Result<Option<SessionState>> {
        let mut updated = None;
        self.inner.update_locked(|raw| {
            let mut map: HashMap<String, SessionState> = self.inner.parse_or_backup_corrupt(raw);
            if let Some(entry) = map.get_mut(name) {
                if entry.endpoint == expected_endpoint {
                    entry.token = token;
                    entry.url = url;
                    entry.token_expires_at = Some(expires_at);
                    updated = Some(entry.clone());
                }
            }
            Ok(serde_json::to_string_pretty(&map)?)
        })?;
        Ok(updated)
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
        let mut settings: Settings = match self
            .inner
            .read_locked()
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
        {
            Some(raw) => match serde_json::from_str(&raw) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!(
                        "[colab] Warning: Could not parse '{}': {err}",
                        self.inner.path.display()
                    );
                    Settings::default()
                }
            },
            None => Settings::default(),
        };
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
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)
        {
            if let Ok(mut line) = serde_json::to_string(&Value::Object(obj)) {
                line.push('\n');
                let locked = f.lock_exclusive().is_ok();
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
                if locked {
                    let _ = f.unlock();
                }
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
        let delays = [10u64, 25, 60, 0];
        let mut last_err = None;
        let mut file_opt = None;
        for delay_ms in delays {
            match File::open(&path) {
                Ok(f) => {
                    file_opt = Some(f);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(err) if delay_ms > 0 && is_transient_windows_fs_error(&err) => {
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("Could not read history '{}'", path.display()))
                }
            }
        }
        let mut f = match file_opt {
            Some(f) => f,
            None => return Err(
                last_err.unwrap_or_else(|| std::io::Error::other("history open failed"))
            )
            .with_context(|| format!("Could not read history '{}'", path.display())),
        };
        let locked = f.lock_shared().is_ok();
        let mut raw = String::new();
        let read_res = f.read_to_string(&mut raw);
        if locked {
            let _ = f.unlock();
        }
        read_res.with_context(|| format!("Could not read history '{}'", path.display()))?;
        Ok(raw
            .lines()
            .map(strip_utf8_bom)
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
            ".hidden",
            "trailing.",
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

        let state_path = dir.path().join("sessions.json");
        let state_store = StateStore::new(Some(&state_path)).unwrap();
        let exp = Utc::now() + chrono::Duration::hours(1);
        state_store
            .add(&SessionState {
                name: "live".to_string(),
                token: "old_tok".to_string(),
                url: "https://old.example".to_string(),
                endpoint: "ep-live".to_string(),
                token_expires_at: None,
                variant: "GPU".to_string(),
                accelerator: "L4".to_string(),
                machine_shape: "STANDARD".to_string(),
                kernel_id: Some("kid-concurrent".to_string()),
                session_id: Some("sid-1".to_string()),
                last_execution: None,
                running: Some("exec".to_string()),
                account: None,
            })
            .unwrap();
        state_store
            .add(&SessionState {
                name: "stale".to_string(),
                token: "t".to_string(),
                url: "https://stale.example".to_string(),
                endpoint: "ep-gone".to_string(),
                token_expires_at: None,
                variant: "DEFAULT".to_string(),
                accelerator: "NONE".to_string(),
                machine_shape: "STANDARD".to_string(),
                kernel_id: None,
                session_id: None,
                last_execution: None,
                running: None,
                account: None,
            })
            .unwrap();

        let mut remote_map = HashMap::new();
        remote_map.insert(
            "ep-live",
            (
                "new_tok".to_string(),
                "https://new.example".to_string(),
                exp,
            ),
        );
        let (reconciled, pruned) = state_store.reconcile_assignments(&remote_map).unwrap();
        assert_eq!(pruned, vec!["stale".to_string()]);
        let live = reconciled.get("live").unwrap();
        assert_eq!(live.token, "new_tok");
        assert_eq!(live.url, "https://new.example");
        assert_eq!(live.kernel_id.as_deref(), Some("kid-concurrent"));
        assert_eq!(live.running.as_deref(), Some("exec"));

        // Second corruption preserves the first `.corrupt.bak` and writes a timestamped backup.
        fs::write(&settings_path, "{ broken again ").unwrap();
        let _ = store.update(|_| Ok(())).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("settings.json.corrupt.bak")).unwrap(),
            "{ broken json "
        );
        let extra_baks = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("settings.json.corrupt.") && n != "settings.json.corrupt.bak"
            })
            .count();
        assert_eq!(extra_baks, 1);

        // Stale caller `add()` must not clobber a concurrently refreshed proxy token on same endpoint.
        let mut stale_caller_copy = live.clone();
        stale_caller_copy.token = "expired_tok".to_string();
        stale_caller_copy.url = "https://expired.example".to_string();
        stale_caller_copy.token_expires_at = Some(exp - chrono::Duration::minutes(30));
        stale_caller_copy.running = None;
        state_store.add(&stale_caller_copy).unwrap();

        let after_stale_add = state_store.get("live").unwrap();
        assert_eq!(after_stale_add.token, "new_tok");
        assert_eq!(after_stale_add.url, "https://new.example");
        assert_eq!(after_stale_add.token_expires_at, Some(exp));
        assert_eq!(after_stale_add.running, None);

        // `update_session` mutates targeted fields without resurrecting deleted entries.
        assert!(state_store
            .update_session("missing", |s| s.running = Some("ghost".to_string()))
            .unwrap()
            .is_none());
        state_store
            .update_session("live", |s| s.kernel_id = Some("kid-2".to_string()))
            .unwrap();
        assert_eq!(
            state_store.get("live").unwrap().kernel_id.as_deref(),
            Some("kid-2")
        );

        // `clear_all_proxy_tokens` and `remove_by_endpoint` work atomically.
        assert_eq!(state_store.clear_all_proxy_tokens().unwrap(), 1);
        assert!(state_store.get("live").unwrap().token.is_empty());
        assert_eq!(state_store.remove_by_endpoint("ep-live").unwrap(), 1);
        assert!(state_store.list().is_empty());

        // `HistoryLogger` locked append + read round-trips cleanly.
        let hist = HistoryLogger {
            log_dir: dir.path().join("history"),
        };
        fs::create_dir_all(&hist.log_dir).unwrap();
        hist.log_event("live", "execution", serde_json::json!({ "code": "1+1" }));
        hist.log_event(
            "live",
            "session_terminated",
            serde_json::json!({ "reason": "done" }),
        );
        let events = hist.read_history("live").unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event_type"], "execution");
        assert_eq!(events[1]["reason"], "done");

        // UTF-8 BOM prefixed JSON files (e.g. written by Windows PowerShell 5.1 Set-Content -Encoding UTF8)
        // must parse cleanly without warnings or false-positive `.corrupt.bak` files.
        let bom_sessions = dir.path().join("bom_sessions.json");
        let bom_payload = "\u{feff}{\"bom-vm\":{\"name\":\"bom-vm\",\"token\":\"tok\",\"url\":\"https://example.colab.dev\",\"endpoint\":\"m-s-bom\"}}";
        fs::write(&bom_sessions, bom_payload.as_bytes()).unwrap();
        let bom_store = StateStore::new(Some(&bom_sessions)).unwrap();
        let loaded_bom = bom_store
            .get("bom-vm")
            .expect("BOM sessions.json should parse");
        assert_eq!(loaded_bom.endpoint, "m-s-bom");
        bom_store
            .update_session("bom-vm", |s| s.kernel_id = Some("kid-bom".to_string()))
            .unwrap();
        assert!(!dir.path().join("bom_sessions.json.corrupt.bak").exists());
        assert_eq!(
            bom_store.get("bom-vm").unwrap().kernel_id.as_deref(),
            Some("kid-bom")
        );
        #[cfg(windows)]
        {
            let on_disk = fs::read_to_string(&bom_sessions).unwrap();
            assert!(
                on_disk.contains(DPAPI_TOKEN_PREFIX),
                "migrated plaintext sessions.json must seal proxy tokens with DPAPI on write"
            );
            assert!(
                !on_disk.contains("\"token\": \"tok\""),
                "plaintext proxy token must not remain on disk after write"
            );
        }
    }

    #[test]
    fn multi_account_reconciliation_isolates_concurrent_accounts_and_validates_identifiers() {
        assert_eq!(validate_user_alias("Work_01").unwrap(), "work_01");
        assert!(validate_user_alias("all").is_err());
        assert!(validate_user_alias("../evil").is_err());
        assert_eq!(validate_secret_key("HF_TOKEN").unwrap(), "HF_TOKEN");
        assert_eq!(validate_secret_key("api.key-1").unwrap(), "api.key-1");
        assert!(validate_secret_key("1BAD").is_err());
        assert!(validate_secret_key("BAD=VAL").is_err());

        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("sessions.json");
        let store = StateStore::new(Some(&state_path)).unwrap();
        let exp = Utc::now() + chrono::Duration::hours(1);

        store
            .add(&SessionState {
                name: "vm-default".to_string(),
                token: "tok-def".to_string(),
                url: "https://def.colab.dev".to_string(),
                endpoint: "ep-def".to_string(),
                token_expires_at: Some(exp),
                variant: "GPU".to_string(),
                accelerator: "L4".to_string(),
                machine_shape: "STANDARD".to_string(),
                kernel_id: None,
                session_id: None,
                last_execution: None,
                running: None,
                account: None,
            })
            .unwrap();
        store
            .add(&SessionState {
                name: "vm-work".to_string(),
                token: "tok-work".to_string(),
                url: "https://work.colab.dev".to_string(),
                endpoint: "ep-work".to_string(),
                token_expires_at: Some(exp),
                variant: "GPU".to_string(),
                accelerator: "G4".to_string(),
                machine_shape: "STANDARD".to_string(),
                kernel_id: None,
                session_id: None,
                last_execution: None,
                running: None,
                account: Some("work".to_string()),
            })
            .unwrap();

        // Reconciling 'work' with empty remote assignments prunes ONLY 'vm-work', keeping 'vm-default' alive.
        let empty_remote = HashMap::new();
        let (remaining, pruned) = store
            .reconcile_assignments_for_account("work", &empty_remote)
            .unwrap();
        assert_eq!(pruned, vec!["vm-work".to_string()]);
        assert!(remaining.contains_key("vm-default"));
        assert_eq!(remaining.get("vm-default").unwrap().token, "tok-def");
    }
}
