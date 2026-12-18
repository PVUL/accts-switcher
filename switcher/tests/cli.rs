//! End-to-end tests that run the compiled `accts-switcher` binary against an
//! isolated fake `$HOME`, exercising the real symlink + metadata behaviour.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

struct Harness {
    _dir: TempDir,
    home: PathBuf,
    config: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let config = dir.path().join("config");
        std::fs::create_dir_all(&home).unwrap();
        Harness {
            _dir: dir,
            home,
            config,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_accts-switcher"))
            .args(args)
            .env("ACCTS_SWITCHER_HOME", &self.home)
            .env("ACCTS_SWITCHER_CONFIG_DIR", &self.config)
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("CLAUDE_SWITCHER_PIN")
            .output()
            .expect("failed to run accts-switcher")
    }

    fn active_link(&self) -> PathBuf {
        self.home.join(".claude-switcher")
    }

    fn link_target(&self) -> Option<PathBuf> {
        std::fs::read_link(self.active_link()).ok()
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write_account(dir: &Path, email: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join(".claude.json"),
        format!(r#"{{"oauthAccount":{{"emailAddress":"{email}"}}}}"#),
    )
    .unwrap();
}

#[test]
fn first_add_becomes_active_and_creates_symlink() {
    let h = Harness::new();
    let out = h.run(&["add", "work"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let target = h.link_target().expect("symlink should exist");
    assert_eq!(target, h.home.join(".claude-work"));
    assert!(h.home.join(".claude-work").is_dir());

    let current = h.run(&["current"]);
    assert_eq!(stdout(&current).trim(), "work");
}

#[test]
fn switch_repoints_symlink() {
    let h = Harness::new();
    h.run(&["add", "work"]);
    h.run(&["add", "personal"]);

    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-work"));
    let out = h.run(&["switch", "personal"]);
    assert!(out.status.success());
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-personal"));
}

#[test]
fn current_shows_detected_email() {
    let h = Harness::new();
    h.run(&["add", "work"]);
    write_account(&h.home.join(".claude-work"), "paul@nhost.io");
    let out = h.run(&["current"]);
    assert_eq!(stdout(&out).trim(), "work (paul@nhost.io)");
}

#[test]
fn rename_moves_directory_and_repoints() {
    let h = Harness::new();
    h.run(&["add", "work"]);
    write_account(&h.home.join(".claude-work"), "paul@nhost.io");

    let out = h.run(&["rename", "work", "client"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    assert!(!h.home.join(".claude-work").exists());
    assert!(h.home.join(".claude-client").is_dir());
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-client"));
    // Email survives the move because it lives in the moved directory.
    assert_eq!(stdout(&h.run(&["current"])).trim(), "client (paul@nhost.io)");
}

#[test]
fn remove_keeps_directory_and_switches_active() {
    let h = Harness::new();
    h.run(&["add", "work"]);
    h.run(&["add", "personal"]);
    // work is active; remove it.
    let out = h.run(&["remove", "work"]);
    assert!(out.status.success());
    // Directory is kept.
    assert!(h.home.join(".claude-work").is_dir());
    // Active fell back to the remaining profile.
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-personal"));
    assert_eq!(stdout(&h.run(&["current"])).trim(), "personal");
}

#[test]
fn remove_purge_deletes_directory() {
    let h = Harness::new();
    h.run(&["add", "work"]);
    h.run(&["add", "personal"]);
    let out = h.run(&["remove", "personal", "--purge"]);
    assert!(out.status.success());
    assert!(!h.home.join(".claude-personal").exists());
}

#[test]
fn list_json_is_valid_and_complete() {
    let h = Harness::new();
    h.run(&["add", "work"]);
    write_account(&h.home.join(".claude-work"), "paul@nhost.io");
    let out = h.run(&["list", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "work");
    assert_eq!(arr[0]["email"], "paul@nhost.io");
    assert_eq!(arr[0]["active"], true);
    assert_eq!(arr[0]["authenticated"], true);
}

#[test]
fn duplicate_add_fails() {
    let h = Harness::new();
    assert!(h.run(&["add", "work"]).status.success());
    let out = h.run(&["add", "work"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));
}

#[test]
fn invalid_name_is_rejected() {
    let h = Harness::new();
    let out = h.run(&["add", "bad/name"]);
    assert!(!out.status.success());
}

#[test]
fn switch_unknown_profile_fails() {
    let h = Harness::new();
    let out = h.run(&["switch", "ghost"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not exist"));
}

#[test]
fn adopt_registers_existing_dir_in_place() {
    let h = Harness::new();
    // A pre-existing, signed-in config directory.
    write_account(&h.home.join(".claude-work"), "paul@nhost.io");
    let out = h.run(&["adopt", "work", "--path", h.home.join(".claude-work").to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // First adopted profile becomes active and is not copied.
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-work"));
    assert_eq!(stdout(&h.run(&["current"])).trim(), "work (paul@nhost.io)");
}

#[test]
fn adopt_default_derives_name_and_migrates_state() {
    let h = Harness::new();
    // Mimic the default install: config dir at ~/.claude, state at ~/.claude.json.
    std::fs::create_dir_all(h.home.join(".claude")).unwrap();
    std::fs::write(
        h.home.join(".claude.json"),
        r#"{"oauthAccount":{"emailAddress":"paul@nhost.io"}}"#,
    )
    .unwrap();

    let out = h.run(&["adopt", "--migrate-state"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // Name derived from ~/.claude -> "default".
    assert_eq!(stdout(&h.run(&["current"])).trim(), "default (paul@nhost.io)");
    // State was copied into the profile dir; original left untouched.
    assert!(h.home.join(".claude/.claude.json").is_file());
    assert!(h.home.join(".claude.json").is_file());
}

#[test]
fn adopt_scan_finds_all_unmanaged_configs() {
    let h = Harness::new();
    write_account(&h.home.join(".claude-work"), "paul@nhost.io");
    write_account(&h.home.join(".claude-client"), "acme@client.com");
    std::fs::create_dir_all(h.home.join(".claudebar")).unwrap(); // not a claude config

    let out = h.run(&["adopt", "--scan"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let listed = stdout(&h.run(&["list"]));
    assert!(listed.contains("work"), "{listed}");
    assert!(listed.contains("client"), "{listed}");
    assert!(!listed.contains("claudebar"), "{listed}");

    // Re-scanning adopts nothing new.
    let again = h.run(&["adopt", "--scan"]);
    assert!(stdout(&again).contains("No un-managed"));
}

#[test]
fn list_orders_active_first_then_by_recency() {
    use std::time::{Duration, SystemTime};
    let h = Harness::new();
    for name in ["old", "recent", "never", "active"] {
        let dir = h.home.join(format!(".claude-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        h.run(&["adopt", name, "--path", dir.to_str().unwrap()]);
    }
    // Give three of them activity files with distinct mtimes.
    let now = SystemTime::now();
    let stamp = |name: &str, ago: u64| {
        let p = h.home.join(format!(".claude-{name}/history.jsonl"));
        std::fs::write(&p, "{}").unwrap();
        let t = now - Duration::from_secs(ago);
        filetime::set_file_mtime(&p, filetime::FileTime::from_system_time(t)).ok();
    };
    stamp("active", 10_000);
    stamp("old", 5_000);
    stamp("recent", 100);
    // 'never' has no activity file.
    h.run(&["switch", "active"]);

    let out = h.run(&["list", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let order: Vec<&str> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    // active (pinned) -> recent -> old -> never (no usage, last).
    assert_eq!(order, vec!["active", "recent", "old", "never"], "got {order:?}");
}

#[test]
fn bootstrap_shows_current_account_on_first_run() {
    let h = Harness::new();
    // Existing default config the user is already signed in to, nothing managed.
    std::fs::create_dir_all(h.home.join(".claude")).unwrap();
    std::fs::write(
        h.home.join(".claude.json"),
        r#"{"oauthAccount":{"emailAddress":"paul@nhost.io"}}"#,
    )
    .unwrap();

    // `current` (a read command) auto-imports on first use.
    let out = h.run(&["current"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout(&out).trim(), "default (paul@nhost.io)");
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude"));
}

#[test]
fn symlink_is_source_of_truth_after_external_change() {
    let h = Harness::new();
    h.run(&["add", "work"]);
    h.run(&["add", "personal"]);
    // Simulate an external tool repointing the symlink directly.
    let link = h.active_link();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(h.home.join(".claude-personal"), &link).unwrap();
    // accts-switcher should report the profile the symlink points at, not its cache.
    assert_eq!(stdout(&h.run(&["current"])).trim(), "personal");
}

#[test]
fn legacy_env_names_are_still_honored() {
    // Pre-rename setups export CLAUDE_SWITCHER_HOME / _CONFIG_DIR; they must
    // keep steering the binary after the accts-switcher rename.
    let h = Harness::new();
    let out = Command::new(env!("CARGO_BIN_EXE_accts-switcher"))
        .args(["add", "work"])
        .env_remove("ACCTS_SWITCHER_HOME")
        .env_remove("ACCTS_SWITCHER_CONFIG_DIR")
        .env("CLAUDE_SWITCHER_HOME", &h.home)
        .env("CLAUDE_SWITCHER_CONFIG_DIR", &h.config)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(h.link_target(), Some(h.home.join(".claude-work")));
    assert!(h.config.join("profiles.json").is_file());
}

#[test]
fn legacy_config_dir_is_migrated_with_a_back_compat_link() {
    // No config override: the binary derives <home>/.config/accts-switcher and
    // must carry an existing <home>/.config/claude-switcher over.
    let h = Harness::new();
    let legacy = h.home.join(".config").join("claude-switcher");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(
        legacy.join("profiles.json"),
        r#"{"profiles":[{"name":"work","path":"~/.claude-work"}]}"#,
    )
    .unwrap();
    std::fs::create_dir_all(h.home.join(".claude-work")).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_accts-switcher"))
        .args(["list"])
        .env("ACCTS_SWITCHER_HOME", &h.home)
        .env_remove("ACCTS_SWITCHER_CONFIG_DIR")
        .env_remove("CLAUDE_SWITCHER_CONFIG_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("work"), "profiles carried over: {}", stdout(&out));

    let new = h.home.join(".config").join("accts-switcher");
    assert!(new.join("profiles.json").is_file());
    assert!(legacy.is_symlink(), "legacy readers (trzq) still find profiles.json");
}

// ---- ChatGPT (pi openai-codex) -------------------------------------------------

/// An unsigned JWT with the claims accts-switcher reads.
fn fake_codex_token(email: &str, plan: &str) -> String {
    fn b64(s: &str) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let b = s.as_bytes();
        let mut out = String::new();
        for c in b.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..=c.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        out
    }
    let payload = format!(
        r#"{{"https://api.openai.com/auth":{{"chatgpt_plan_type":"{plan}","chatgpt_account_id":"acct"}},"https://api.openai.com/profile":{{"email":"{email}"}}}}"#
    );
    format!("{}.{}.sig", b64(r#"{"alg":"none"}"#), b64(&payload))
}

fn codex_run(h: &Harness, args: &[&str]) -> Output {
    let mut full = vec!["codex"];
    full.extend_from_slice(args);
    Command::new(env!("CARGO_BIN_EXE_accts-switcher"))
        .args(&full)
        .env("ACCTS_SWITCHER_HOME", &h.home)
        .env("ACCTS_SWITCHER_CONFIG_DIR", &h.config)
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .unwrap()
}

#[test]
fn active_overrides_saved_defaults_until_switching_providers() {
    let h = Harness::new();
    let accounts = h.config.join("openai-codex");
    std::fs::create_dir_all(&accounts).unwrap();
    for name in ["work", "other"] {
        assert!(h.run(&["add", name]).status.success());
        std::fs::write(
            accounts.join(format!("{name}.auth.json")),
            r#"{"openai-codex":{"type":"oauth","access":"fake","refresh":"r","expires":9999999999999,"accountId":"acct"}}"#,
        )
        .unwrap();
    }
    let auth = h.home.join(".pi/agent/auth.json");
    assert!(h.run(&["codex", "default", "other"]).status.success());
    assert_eq!(std::fs::read_link(&auth).unwrap(), accounts.join("other.auth.json"));
    assert!(h.run(&["default", "other"]).status.success());
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-work"));
    assert_eq!(stdout(&h.run(&["current"])).trim(), "work");

    assert!(!h.run(&["default", "missing"]).status.success());
    assert!(h.run(&["codex", "switch", "work"]).status.success());
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-other"));
    assert_eq!(std::fs::read_link(&auth).unwrap(), accounts.join("work.auth.json"));
    let out = h.run(&["codex", "list", "--json"]);
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list[0]["name"], "work");
    assert_eq!(list[0]["active"], true);
    assert_eq!(list[1]["default"], true);
    assert_eq!(list[1]["linked"], false);

    assert!(h.run(&["codex", "rename", "other", "renamed"]).status.success());
    assert!(h.run(&["switch", "work"]).status.success());
    assert_eq!(std::fs::read_link(&auth).unwrap(), accounts.join("renamed.auth.json"));
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-work"));
    assert!(h.run(&["remove", "other"]).status.success());
    assert!(h.run(&["codex", "switch", "work"]).status.success());
    assert_eq!(h.link_target().unwrap(), h.home.join(".claude-work"));
}

#[test]
fn codex_adopt_list_switch_round_trip() {
    let h = Harness::new();
    let agent = h.home.join(".pi/agent");
    std::fs::create_dir_all(&agent).unwrap();
    let auth = agent.join("auth.json");
    let cred = |email: &str, plan: &str| {
        format!(
            r#"{{"openai-codex":{{"type":"oauth","access":"{}","refresh":"r","expires":9999999999999,"accountId":"acct"}}}}"#,
            fake_codex_token(email, plan)
        )
    };
    // pi was signed in by hand; adopt that login.
    std::fs::write(&auth, cred("me@x.co", "plus")).unwrap();
    let out = codex_run(&h, &["adopt", "mine"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(std::fs::symlink_metadata(&auth).unwrap().file_type().is_symlink());

    // A second account (as if signed in via the TUI) — seed its file + metadata.
    let second = h.config.join("openai-codex").join("pro.auth.json");
    std::fs::write(&second, cred("pro@x.co", "pro")).unwrap();
    let meta_path = h.config.join("openai-codex").join("accounts.json");
    let mut meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
    meta["profiles"].as_array_mut().unwrap().push(serde_json::json!({"name":"pro","email":"pro@x.co"}));
    std::fs::write(&meta_path, meta.to_string()).unwrap();

    let list = codex_run(&h, &["list", "--json"]);
    let items: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(items[0]["name"], "mine");
    assert_eq!(items[0]["active"], true);
    assert_eq!(items[0]["plan"], "Plus");
    assert_eq!(items[1]["email"], "pro@x.co");

    let sw = codex_run(&h, &["switch", "pro"]);
    assert!(sw.status.success(), "{}", String::from_utf8_lossy(&sw.stderr));
    assert_eq!(std::fs::read_link(&auth).unwrap(), second);
    assert_eq!(stdout(&codex_run(&h, &["current"])).trim(), "pro (pro@x.co · Pro)");

    // Aliases resolve to the same command group; Claude listing is unaffected.
    let alias = Command::new(env!("CARGO_BIN_EXE_accts-switcher"))
        .args(["chatgpt", "current"])
        .env("ACCTS_SWITCHER_HOME", &h.home)
        .env("ACCTS_SWITCHER_CONFIG_DIR", &h.config)
        .env_remove("PI_CODING_AGENT_DIR")
        .output()
        .unwrap();
    assert!(stdout(&alias).starts_with("pro"));
    let claude: serde_json::Value = serde_json::from_slice(&h.run(&["list", "--json"]).stdout).unwrap();
    assert_eq!(claude.as_array().map(|a| a.len()), Some(0));

    let rn = codex_run(&h, &["rename", "pro", "big"]);
    assert!(rn.status.success());
    assert_eq!(std::fs::read_link(&auth).unwrap(), h.config.join("openai-codex").join("big.auth.json"));
}
