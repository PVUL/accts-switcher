//! Persistent preferences and cached profile information. Symlinks remain
//! authoritative for the live accounts; saved defaults are independent.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::symlink;
use crate::usage::UsageCache;

/// Metadata for a single profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileMeta {
    pub name: String,
    /// Stored in portable `~`-relative form when possible.
    pub path: String,
    /// Cached email, refreshed from `.claude.json` whenever we detect it live.
    /// (Last-used is derived from filesystem activity, not stored here.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// A ChatGPT (pi `openai-codex`) account. Its auth file lives at a derived
/// path (`<config_dir>/openai-codex/<name>.auth.json`), so only the name and
/// the bound identity are stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexProfileMeta {
    pub name: String,
    /// Bound account email, set at first sign-in and never silently rebound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// The ChatGPT accounts list. Stored in its **own file**
/// (`<config_dir>/openai-codex/accounts.json`), not in `profiles.json`: older
/// binaries still running somewhere (a long-lived pi session's PATH pins the
/// build it started with; a machine not yet reinstalled) rewrite
/// profiles.json with only the fields they know, which silently dropped this
/// section. A file they've never heard of is safe from them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexMeta {
    /// Cached active name. pi's auth.json symlink remains authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    #[serde(default)]
    pub profiles: Vec<CodexProfileMeta>,
}

impl CodexMeta {
    pub fn is_empty(&self) -> bool {
        self.active.is_none() && self.profiles.is_empty()
    }

    pub fn find(&self, name: &str) -> Option<&CodexProfileMeta> {
        self.profiles.iter().find(|p| p.name == name)
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut CodexProfileMeta> {
        self.profiles.iter_mut().find(|p| p.name == name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.find(name).is_some()
    }
}

/// Top-level document written to disk.
/// User-adjustable settings, persisted alongside the profiles so they survive
/// across sessions. The polling interval can be hand-edited in the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Whether the TUI polls usage on a timer.
    #[serde(default, rename = "autoRefresh")]
    pub auto_refresh: bool,
    /// Auto-refresh interval in seconds (default 5 minutes).
    #[serde(default = "default_poll_interval", rename = "pollIntervalSecs")]
    pub poll_interval_secs: u64,
    /// Whether the TUI renders the compact, one-line-per-profile view.
    #[serde(default, rename = "compactView")]
    pub compact: bool,
}

fn default_poll_interval() -> u64 {
    300
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            auto_refresh: false,
            poll_interval_secs: default_poll_interval(),
            compact: false,
        }
    }
}

// Note: no `Eq` — the usage cache carries `f64` utilization values.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    /// Cached active-profile name. The symlink remains authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    #[serde(default)]
    pub profiles: Vec<ProfileMeta>,
    /// Explicit account preferences keyed by provider ID. Unlike the live
    /// links, these survive activating another account on the same provider.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub defaults: BTreeMap<String, String>,
    /// Directories the user explicitly declined to adopt, in portable
    /// `~`-relative form. Discovery skips these so the setup wizard stops
    /// re-offering a directory the user has already said no to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    #[serde(default)]
    pub settings: Settings,
    /// Last usage snapshot, reused while still within the poll interval.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "usageCache")]
    pub usage_cache: Option<UsageCache>,
    /// ChatGPT accounts for pi's openai-codex provider. Persisted separately
    /// (see [`CodexMeta`]); only *read* from profiles.json, to carry over
    /// accounts saved there by the first ChatGPT-capable build.
    #[serde(default, skip_serializing, rename = "openaiCodex")]
    pub codex: CodexMeta,
}

impl Metadata {
    /// Load metadata, returning an empty document if the file does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        let mut meta: Metadata = read_json(path)?.unwrap_or_default();
        // The separate ChatGPT file wins; profiles.json's copy is only a
        // one-time carry-over from the build that stored it there.
        if let Some(codex) = read_json::<CodexMeta>(&codex_file(path))? {
            meta.codex = codex;
        }
        Ok(meta)
    }

    /// Read-modify-write: under a lock, load the *latest* file, apply `f`, and
    /// save. For writers that run long after they loaded (a usage refresh that
    /// spent seconds on the network, a TUI left open), so they change only
    /// their own fields instead of writing back a stale copy over whatever
    /// another process saved meanwhile (e.g. a sign-in).
    pub fn update(path: &Path, f: impl FnOnce(&mut Metadata)) -> Result<Metadata> {
        let _lock = lock(path);
        let mut meta = Self::load(path)?;
        f(&mut meta);
        meta.save(path)?;
        Ok(meta)
    }

    /// Persist metadata atomically (write to a temp file, then rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut json = serde_json::to_string_pretty(self).expect("metadata is always serializable");
        json.push('\n');
        symlink::atomic_write(path, json.as_bytes())?;
        let codex_path = codex_file(path);
        if !self.codex.is_empty() || codex_path.exists() {
            let mut json = serde_json::to_string_pretty(&self.codex).expect("serializable");
            json.push('\n');
            symlink::atomic_write(&codex_path, json.as_bytes())?;
        }
        Ok(())
    }

    pub fn find(&self, name: &str) -> Option<&ProfileMeta> {
        self.profiles.iter().find(|p| p.name == name)
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut ProfileMeta> {
        self.profiles.iter_mut().find(|p| p.name == name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.profiles.iter().any(|p| p.name == name)
    }
}

/// The ChatGPT accounts file that sits beside `profiles.json`.
pub fn codex_file(profiles_json: &Path) -> std::path::PathBuf {
    profiles_json
        .parent()
        .unwrap_or(Path::new("."))
        .join(crate::codex::PROVIDER_ID)
        .join("accounts.json")
}

/// Parse a JSON file; `None` when missing or empty.
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read_to_string(path) {
        Ok(contents) if contents.trim().is_empty() => Ok(None),
        Ok(contents) => serde_json::from_str(&contents).map(Some).map_err(|source| Error::Metadata {
            path: path.display().to_string(),
            source,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Best-effort lock on `profiles.json` (the same mkdir-lock pi uses for its
/// auth file). Proceeds unlocked if it can't be had quickly — a stuck lock
/// must never wedge the tool.
pub fn lock(path: &Path) -> Option<crate::codex::FileLock> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    crate::codex::FileLock::acquire(path, std::time::Duration::from_secs(2)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn missing_file_is_empty() {
        let dir = tempdir().unwrap();
        let meta = Metadata::load(&dir.path().join("nope.json")).unwrap();
        assert_eq!(meta, Metadata::default());
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let meta = Metadata {
            active: Some("work".into()),
            profiles: vec![ProfileMeta {
                name: "work".into(),
                path: "~/.claude-work".into(),
                email: Some("paul@nhost.io".into()),
            }],
            defaults: BTreeMap::from([("claude".into(), "work".into())]),
            ignored: vec!["~/.claude".into()],
            settings: Settings {
                auto_refresh: true,
                poll_interval_secs: 300,
                compact: false,
            },
            usage_cache: None,
            codex: CodexMeta {
                active: Some("plus".into()),
                profiles: vec![CodexProfileMeta { name: "plus".into(), email: Some("a@b.co".into()) }],
            },
        };
        meta.save(&path).unwrap();
        let reloaded = Metadata::load(&path).unwrap();
        assert_eq!(meta, reloaded);
    }

    #[test]
    fn rejects_malformed_json() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        fs::write(&path, "{ not json").unwrap();
        assert!(matches!(Metadata::load(&path), Err(Error::Metadata { .. })));
    }

    #[test]
    fn chatgpt_accounts_survive_an_old_binary_rewriting_profiles_json() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut meta = Metadata::default();
        meta.codex.profiles.push(CodexProfileMeta { name: "gpt".into(), email: None });
        meta.save(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("openaiCodex"), "not stored in profiles.json");

        // An old build rewrites profiles.json knowing only Claude fields.
        fs::write(&path, r#"{"profiles":[]}"#).unwrap();
        assert_eq!(Metadata::load(&path).unwrap().codex.profiles.len(), 1);
    }

    #[test]
    fn carries_over_accounts_saved_in_profiles_json() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        fs::write(&path, r#"{"profiles":[],"openaiCodex":{"profiles":[{"name":"gpt"}]}}"#).unwrap();
        let meta = Metadata::load(&path).unwrap();
        assert_eq!(meta.codex.profiles[0].name, "gpt");
        meta.save(&path).unwrap();
        assert!(codex_file(&path).is_file(), "moved to its own file on next save");
        assert!(!fs::read_to_string(&path).unwrap().contains("openaiCodex"));
    }
}
