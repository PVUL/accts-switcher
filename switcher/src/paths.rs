//! Filesystem locations used by accts-switcher.
//!
//! Everything is derived from two roots:
//!   * `home`       — where the profile directories and the active symlink live.
//!   * `config_dir` — where the metadata file (`profiles.json`) lives.
//!
//! Both can be overridden with environment variables, which keeps the whole
//! program testable without touching the real `$HOME`:
//!   * `ACCTS_SWITCHER_HOME`       overrides the home root.
//!   * `ACCTS_SWITCHER_CONFIG_DIR` overrides the config directory.
//!
//! The pre-rename `CLAUDE_SWITCHER_*` names are still honored as fallbacks, and
//! a legacy `~/.config/claude-switcher` is migrated in place (see
//! [`migrate_legacy_config_dir`]).

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Name of the symlink that every consumer (`claude-switcher-exec`, Pi, wrappers)
/// points `CLAUDE_CONFIG_DIR` at. Kept under its pre-rename name on purpose:
/// shell profiles and tools already export it.
pub const ACTIVE_LINK: &str = ".claude-switcher";

/// Prefix for the per-profile Claude configuration directories.
pub const PROFILE_PREFIX: &str = ".claude-";

/// The profile name that would collide with the active symlink (the suffix of
/// [`ACTIVE_LINK`], e.g. `switcher` for `.claude-switcher`) and is therefore
/// reserved.
pub fn reserved_name() -> &'static str {
    ACTIVE_LINK.strip_prefix(PROFILE_PREFIX).unwrap_or("")
}

/// Config directory name under `~/.config`.
pub const CONFIG_DIR_NAME: &str = "accts-switcher";

/// The pre-rename config directory name, migrated to [`CONFIG_DIR_NAME`].
pub const LEGACY_CONFIG_DIR_NAME: &str = "claude-switcher";

/// Read `ACCTS_SWITCHER_<suffix>`, falling back to the pre-rename
/// `CLAUDE_SWITCHER_<suffix>` so existing setups keep working.
pub fn env_var(suffix: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("ACCTS_SWITCHER_{suffix}"))
        .or_else(|| std::env::var_os(format!("CLAUDE_SWITCHER_{suffix}")))
}

/// Resolved locations for the current invocation.
#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub config_dir: PathBuf,
}

impl Paths {
    /// Discover paths from the environment (or the overrides above).
    pub fn discover() -> Result<Self> {
        let home = match env_var("HOME") {
            Some(h) => PathBuf::from(h),
            None => dirs::home_dir().ok_or(Error::NoHomeDir)?,
        };
        let config_dir = match env_var("CONFIG_DIR") {
            Some(c) => PathBuf::from(c),
            None => {
                let parent = home.join(".config");
                migrate_legacy_config_dir(&parent);
                parent.join(CONFIG_DIR_NAME)
            }
        };
        Ok(Self { home, config_dir })
    }

    /// Build paths explicitly (used by tests).
    #[cfg(test)]
    pub fn with_roots(home: impl Into<PathBuf>, config_dir: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            config_dir: config_dir.into(),
        }
    }

    /// The active-profile symlink, e.g. `~/.claude-switcher`.
    pub fn active_link(&self) -> PathBuf {
        self.home.join(ACTIVE_LINK)
    }

    /// Default directory for a profile of the given name, e.g. `~/.claude-work`.
    pub fn default_profile_path(&self, name: &str) -> PathBuf {
        self.home.join(format!("{PROFILE_PREFIX}{name}"))
    }

    /// The metadata file: `<config_dir>/profiles.json`.
    pub fn metadata_file(&self) -> PathBuf {
        self.config_dir.join("profiles.json")
    }

    /// Which provider is primary (the one whose linked account is *the* active
    /// account). Its own tiny file so older binaries that rewrite profiles.json
    /// with only the fields they know can't drop it.
    pub fn primary_file(&self) -> PathBuf {
        self.config_dir.join("primary")
    }

    /// Expand a stored path that may begin with `~`.
    pub fn expand(&self, raw: &str) -> PathBuf {
        if let Some(rest) = raw.strip_prefix("~/") {
            self.home.join(rest)
        } else if raw == "~" {
            self.home.clone()
        } else {
            PathBuf::from(raw)
        }
    }

    /// Contract an absolute path back to `~`-relative form for portable storage.
    pub fn contract(&self, path: &Path) -> String {
        match path.strip_prefix(&self.home) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        }
    }
}

/// One-time move of `<parent>/claude-switcher` to `<parent>/accts-switcher`,
/// leaving a symlink at the old path so readers that still look there (trzq's
/// collector, older builds on the same machine) keep finding `profiles.json`.
/// A `rename(2)`, never a copy. If the rename fails, the legacy dir stays the
/// only copy and we symlink new -> old instead, so state is never split.
pub fn migrate_legacy_config_dir(parent: &Path) {
    let new = parent.join(CONFIG_DIR_NAME);
    let legacy = parent.join(LEGACY_CONFIG_DIR_NAME);
    // Already migrated (or fresh install), or the legacy path is our own
    // back-compat symlink: nothing to do.
    if new.exists() || new.is_symlink() || legacy.is_symlink() || !legacy.is_dir() {
        return;
    }
    if std::fs::rename(&legacy, &new).is_ok() {
        let _ = crate::symlink::atomic_symlink(Path::new(CONFIG_DIR_NAME), &legacy);
    } else {
        // Couldn't move it — point the new name at the old dir so state is shared.
        let _ = crate::symlink::atomic_symlink(Path::new(LEGACY_CONFIG_DIR_NAME), &new);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Paths {
        Paths::with_roots("/home/alice", "/home/alice/.config/accts-switcher")
    }

    #[test]
    fn expands_tilde() {
        let p = paths();
        assert_eq!(p.expand("~/.claude-work"), PathBuf::from("/home/alice/.claude-work"));
        assert_eq!(p.expand("~"), PathBuf::from("/home/alice"));
        assert_eq!(p.expand("/abs/path"), PathBuf::from("/abs/path"));
    }

    #[test]
    fn contracts_to_tilde() {
        let p = paths();
        assert_eq!(p.contract(Path::new("/home/alice/.claude-work")), "~/.claude-work");
        assert_eq!(p.contract(Path::new("/home/alice")), "~");
        assert_eq!(p.contract(Path::new("/other/place")), "/other/place");
    }

    #[test]
    fn derived_locations() {
        let p = paths();
        assert_eq!(p.active_link(), PathBuf::from("/home/alice/.claude-switcher"));
        assert_eq!(p.default_profile_path("work"), PathBuf::from("/home/alice/.claude-work"));
        assert_eq!(
            p.metadata_file(),
            PathBuf::from("/home/alice/.config/accts-switcher/profiles.json")
        );
    }

    #[test]
    fn migrates_legacy_config_dir_and_leaves_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path();
        let legacy = parent.join(LEGACY_CONFIG_DIR_NAME);
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("profiles.json"), "{}").unwrap();

        migrate_legacy_config_dir(parent);

        let new = parent.join(CONFIG_DIR_NAME);
        assert!(new.is_dir() && !new.is_symlink(), "moved, not linked");
        assert_eq!(std::fs::read_to_string(new.join("profiles.json")).unwrap(), "{}");
        assert!(legacy.is_symlink(), "old path still resolves for legacy readers");
        assert_eq!(std::fs::read_to_string(legacy.join("profiles.json")).unwrap(), "{}");

        // Idempotent.
        migrate_legacy_config_dir(parent);
        assert!(new.is_dir() && legacy.is_symlink());
    }

    #[test]
    fn migration_is_a_noop_on_fresh_installs() {
        let dir = tempfile::tempdir().unwrap();
        migrate_legacy_config_dir(dir.path());
        assert!(!dir.path().join(CONFIG_DIR_NAME).exists());
        assert!(!dir.path().join(LEGACY_CONFIG_DIR_NAME).exists());
    }
}
