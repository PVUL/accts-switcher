//! ChatGPT accounts for pi's `openai-codex` provider.
//!
//! pi keeps every provider's credential in one file, `~/.pi/agent/auth.json`
//! (`{ "<provider>": <credential>, ... }`), and has no per-account directory or
//! env var to swap. But it **follows a symlinked auth.json**: it writes through
//! the link (`writeFileSync`), locks the *resolved* file (pi #11655), and never
//! caches the target. So the Claude design carries over one-to-one:
//!
//! ```text
//! ~/.config/accts-switcher/openai-codex/work.auth.json      # one pi auth file per account
//! ~/.config/accts-switcher/openai-codex/personal.auth.json
//! ~/.pi/agent/auth.json  ->  …/openai-codex/work.auth.json   # the switch
//! ```
//!
//! Switching re-points the link atomically; nothing is copied. pi's token
//! refreshes land in the active account's own file, which matters because
//! OpenAI refresh tokens are **single-use** — a copied credential goes stale the
//! moment pi refreshes it.
//!
//! Caveat: the link swaps the *whole* auth.json, so any other provider's
//! credential stored there would differ per account. (On Paul's machines the
//! file held only `{}`.)

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// pi's provider id, and the key the credential lives under in auth.json.
pub const PROVIDER_ID: &str = "openai-codex";

/// Human label for this provider.
pub const PROVIDER_LABEL: &str = "ChatGPT";

/// Suffix of each account's auth file inside the accounts dir.
const ACCOUNT_FILE_SUFFIX: &str = ".auth.json";

/// JWT claim namespaces OpenAI puts in its access tokens.
const AUTH_CLAIM: &str = "https://api.openai.com/auth";
const PROFILE_CLAIM: &str = "https://api.openai.com/profile";

/// The credential pi stores for `openai-codex` — byte-compatible with what
/// `/login openai-codex` writes (`type`, `access`, `refresh`, `expires` in epoch
/// millis, `accountId`). Unknown fields are kept so we never strip something a
/// newer pi added.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credential {
    #[serde(rename = "type")]
    pub kind: String,
    pub access: String,
    pub refresh: String,
    pub expires: i64,
    #[serde(rename = "accountId")]
    pub account_id: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Credential {
    /// Build from a token response, deriving `accountId` from the access token
    /// exactly as pi does.
    pub fn from_tokens(access: String, refresh: String, expires_in_secs: i64) -> Option<Self> {
        let account_id = Identity::from_access_token(&access).account_id?;
        Some(Credential {
            kind: "oauth".to_string(),
            access,
            refresh,
            expires: Utc::now().timestamp_millis() + expires_in_secs * 1000,
            account_id,
            extra: serde_json::Map::new(),
        })
    }

    /// Still usable for at least `margin` more.
    pub fn fresh_for(&self, margin: Duration) -> bool {
        self.expires > Utc::now().timestamp_millis() + margin.as_millis() as i64
    }

    pub fn identity(&self) -> Identity {
        Identity::from_access_token(&self.access)
    }
}

/// Who an access token belongs to, read from its (unverified) JWT claims. Only
/// used for display and account binding — never for an auth decision.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub email: Option<String>,
    /// Raw `chatgpt_plan_type`, e.g. "plus", "pro", "team".
    pub plan_type: Option<String>,
    pub account_id: Option<String>,
}

impl Identity {
    pub fn from_access_token(token: &str) -> Self {
        let Some(claims) = jwt_claims(token) else {
            return Identity::default();
        };
        let auth = claims.get(AUTH_CLAIM);
        let s = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
        Identity {
            email: s(claims.get(PROFILE_CLAIM).and_then(|p| p.get("email"))),
            plan_type: s(auth.and_then(|a| a.get("chatgpt_plan_type"))),
            account_id: s(auth.and_then(|a| a.get("chatgpt_account_id"))),
        }
    }

    /// Brief plan label, e.g. "Plus", "Pro", "Team".
    pub fn plan(&self) -> Option<String> {
        self.plan_type.as_deref().map(plan_label)
    }
}

/// `chatgpt_plan_type` -> display label.
pub fn plan_label(raw: &str) -> String {
    match raw {
        "free" => "Free".into(),
        "go" => "Go".into(),
        "plus" => "Plus".into(),
        "pro" => "Pro".into(),
        "team" => "Team".into(),
        "business" => "Business".into(),
        "enterprise" => "Enterprise".into(),
        "edu" => "Edu".into(),
        other => {
            let mut c = other.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
    }
}

/// Decode a JWT's payload without verifying it.
fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    serde_json::from_slice(&b64url_decode(payload)?).ok()
}

// ---- usage ------------------------------------------------------------------

/// ChatGPT's rate-limit status endpoint (what Codex's `/status` reads).
const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

/// Fetch rate-limit usage for a credential. The primary window (5h on paid
/// plans; 30d on free) maps to the first usage row and the secondary (weekly)
/// to the second; each carries its real length so labels stay honest.
pub fn fetch_usage(cred: &Credential) -> Option<crate::usage::Usage> {
    let auth = format!("Bearer {}", cred.access);
    let resp = crate::http::send(
        "GET",
        USAGE_URL,
        &[
            ("Authorization", auth.as_str()),
            ("chatgpt-account-id", cred.account_id.as_str()),
            ("originator", "pi"),
            ("Accept", "application/json"),
        ],
        None,
        8,
    )?;
    if !resp.ok() {
        return None;
    }
    parse_usage(&resp.json()?)
}

fn parse_usage(v: &serde_json::Value) -> Option<crate::usage::Usage> {
    let rl = v.get("rate_limit")?;
    let window = |key: &str| -> Option<crate::usage::Window> {
        let w = rl.get(key)?;
        if w.is_null() {
            return None;
        }
        let resets_at = w
            .get("reset_at")
            .and_then(|r| r.as_i64())
            .and_then(|s| Utc.timestamp_opt(s, 0).single())
            .or_else(|| {
                let after = w.get("reset_after_seconds")?.as_i64()?;
                Some(Utc::now() + chrono::Duration::seconds(after))
            });
        Some(crate::usage::Window {
            utilization: w.get("used_percent")?.as_f64()?,
            resets_at,
            window_secs: w.get("limit_window_seconds").and_then(|s| s.as_i64()),
        })
    };
    let usage = crate::usage::Usage {
        five_hour: window("primary_window"),
        seven_day: window("secondary_window"),
        seven_day_opus: None,
    };
    (usage.five_hour.is_some() || usage.seven_day.is_some()).then_some(usage)
}

// ---- locations ------------------------------------------------------------

/// Where pi and the account files live.
#[derive(Debug, Clone)]
pub struct CodexPaths {
    /// pi's agent dir (`PI_CODING_AGENT_DIR`, default `~/.pi/agent`).
    pub agent_dir: PathBuf,
    /// Our per-account auth files: `<config_dir>/openai-codex`.
    pub accounts_dir: PathBuf,
}

impl CodexPaths {
    pub fn new(home: &Path, config_dir: &Path) -> Self {
        let agent_dir = match std::env::var_os("PI_CODING_AGENT_DIR") {
            Some(d) if !d.is_empty() => expand_tilde(&PathBuf::from(d), home),
            _ => home.join(".pi").join("agent"),
        };
        CodexPaths {
            agent_dir,
            accounts_dir: config_dir.join(PROVIDER_ID),
        }
    }

    /// pi's auth file — the symlink we flip.
    pub fn auth_link(&self) -> PathBuf {
        self.agent_dir.join("auth.json")
    }

    pub fn account_file(&self, name: &str) -> PathBuf {
        self.accounts_dir.join(format!("{name}{ACCOUNT_FILE_SUFFIX}"))
    }

    /// The account name an account file belongs to, if it's one of ours.
    pub fn name_for_file(&self, path: &Path) -> Option<String> {
        let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let dir = canon(&self.accounts_dir);
        let path = if path.is_absolute() { path.to_path_buf() } else { self.agent_dir.join(path) };
        let path = canon(&path);
        if path.parent()? != dir {
            return None;
        }
        path.file_name()?.to_str()?.strip_suffix(ACCOUNT_FILE_SUFFIX).map(str::to_string)
    }
}

fn expand_tilde(p: &Path, home: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => p.to_path_buf(),
    }
}

// ---- account files ---------------------------------------------------------

/// Read a pi auth document (an object). Missing/empty file -> empty object.
pub fn read_auth_doc(path: &Path) -> std::io::Result<serde_json::Map<String, serde_json::Value>> {
    match fs::read_to_string(path) {
        Ok(t) if t.trim().is_empty() => Ok(serde_json::Map::new()),
        Ok(t) => match serde_json::from_str::<serde_json::Value>(t.trim_start_matches('\u{feff}')) {
            Ok(serde_json::Value::Object(m)) => Ok(m),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{} is not a JSON object", path.display()),
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(e) => Err(e),
    }
}

/// The `openai-codex` credential in an auth document, if present and well-formed.
pub fn credential_in(doc: &serde_json::Map<String, serde_json::Value>) -> Option<Credential> {
    serde_json::from_value(doc.get(PROVIDER_ID)?.clone()).ok()
}

/// Read the credential from an account file.
pub fn read_credential(path: &Path) -> Option<Credential> {
    credential_in(&read_auth_doc(path).ok()?)
}

/// Write `doc` to `path` atomically with owner-only permissions (it holds
/// tokens). Temp file + rename, like the rest of the crate.
pub fn write_auth_doc(path: &Path, doc: &serde_json::Map<String, serde_json::Value>) -> std::io::Result<()> {
    let mut json = serde_json::to_string_pretty(doc).expect("auth doc serializes");
    json.push('\n');
    write_private(path, json.as_bytes())
}

/// Atomic, owner-only (0600) write.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    create_private_dir(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("auth"),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e
    })
}

/// `mkdir -p` with 0700 on the leaf (account files are secrets).
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Last time an account file changed (pi rewrites it on every token refresh,
/// and on login) — the ChatGPT analogue of Claude's "last used".
pub fn last_modified(path: &Path) -> Option<DateTime<Utc>> {
    fs::metadata(path).ok()?.modified().ok().map(DateTime::<Utc>::from)
}

// ---- locking (interoperable with pi) ---------------------------------------

/// A held lock on an auth file, released on drop.
///
/// pi guards auth.json with `proper-lockfile`, which `mkdir`s `<resolved>.lock`
/// and treats a lock whose mtime is older than 10s as stale. Taking the same
/// lock before read-modify-write (saving a login, refreshing a token) means we
/// never interleave with a pi refresh — essential with single-use refresh
/// tokens.
pub struct FileLock {
    dir: PathBuf,
}

const LOCK_STALE: Duration = Duration::from_secs(10);

impl FileLock {
    pub fn acquire(file: &Path, wait: Duration) -> std::io::Result<FileLock> {
        let resolved = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        let dir = PathBuf::from(format!("{}.lock", resolved.display()));
        let deadline = SystemTime::now() + wait;
        loop {
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(FileLock { dir }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = fs::metadata(&dir)
                        .and_then(|m| m.modified())
                        .map(|t| t.elapsed().unwrap_or_default() > LOCK_STALE)
                        .unwrap_or(false);
                    if stale {
                        let _ = fs::remove_dir(&dir);
                        continue;
                    }
                    if SystemTime::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            format!("{} is locked (pi is writing it?)", resolved.display()),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.dir);
    }
}

// ---- encoding helpers --------------------------------------------------------

const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Unpadded base64url.
pub fn b64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (chunk.get(1).copied().unwrap_or(0) as u32) << 8
            | chunk.get(2).copied().unwrap_or(0) as u32;
        let chars = chunk.len() + 1;
        for i in 0..chars {
            out.push(B64URL[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// Decode base64url (padded or not; also tolerates standard `+/`).
pub fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// Cryptographically random bytes from the OS.
pub fn random_bytes(n: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf)
}


#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fake, unsigned JWT carrying the claims we read.
    pub fn fake_access_token(email: &str, plan: &str, account: &str) -> String {
        let header = b64url_encode(br#"{"alg":"none"}"#);
        let payload = serde_json::json!({
            AUTH_CLAIM: { "chatgpt_plan_type": plan, "chatgpt_account_id": account },
            PROFILE_CLAIM: { "email": email },
        });
        format!("{header}.{}.sig", b64url_encode(payload.to_string().as_bytes()))
    }

    pub fn fake_credential(email: &str, plan: &str) -> Credential {
        Credential::from_tokens(fake_access_token(email, plan, "acct-1"), "rt".into(), 3600).unwrap()
    }

    #[test]
    fn b64url_round_trips() {
        for s in ["", "f", "fo", "foo", "foob", "fooba", "foobar", "\u{ff}\u{fe}?>"] {
            assert_eq!(b64url_decode(&b64url_encode(s.as_bytes())).unwrap(), s.as_bytes());
        }
        assert_eq!(b64url_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(b64url_encode(&[0xfb, 0xff]), "-_8");
        assert_eq!(b64url_decode("Zm9vYg==").unwrap(), b"foob");
    }

    #[test]
    fn reads_identity_from_access_token() {
        let id = Identity::from_access_token(&fake_access_token("a@b.co", "pro", "acct-9"));
        assert_eq!(id.email.as_deref(), Some("a@b.co"));
        assert_eq!(id.plan().as_deref(), Some("Pro"));
        assert_eq!(id.account_id.as_deref(), Some("acct-9"));
        assert_eq!(Identity::from_access_token("garbage"), Identity::default());
    }

    #[test]
    fn credential_serializes_like_pi() {
        let c = fake_credential("a@b.co", "plus");
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["type"], "oauth");
        assert_eq!(v["accountId"], "acct-1");
        assert!(v["expires"].as_i64().unwrap() > Utc::now().timestamp_millis());
        // Round-trips, keeping unknown fields.
        let mut v2 = v.clone();
        v2["futureField"] = serde_json::json!(1);
        let back: Credential = serde_json::from_value(v2.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), v2);
    }

    #[test]
    fn account_files_are_private_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accts").join("w.auth.json");
        let mut doc = serde_json::Map::new();
        doc.insert(PROVIDER_ID.into(), serde_json::to_value(fake_credential("a@b.co", "plus")).unwrap());
        write_auth_doc(&path, &doc).unwrap();
        assert_eq!(read_credential(&path).unwrap().identity().email.as_deref(), Some("a@b.co"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        assert!(read_auth_doc(&dir.path().join("missing")).unwrap().is_empty());
    }

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        fs::write(&file, "{}").unwrap();
        let held = FileLock::acquire(&file, Duration::from_millis(10)).unwrap();
        assert!(FileLock::acquire(&file, Duration::from_millis(100)).is_err());
        drop(held);
        assert!(FileLock::acquire(&file, Duration::from_millis(10)).is_ok());
    }

    #[test]
    fn parses_wham_usage() {
        let body = serde_json::json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "primary_window": { "used_percent": 12.5, "limit_window_seconds": 18000, "reset_after_seconds": 100, "reset_at": 1_900_000_000 },
                "secondary_window": { "used_percent": 3, "limit_window_seconds": 604800, "reset_after_seconds": 5000 }
            }
        });
        let u = parse_usage(&body).unwrap();
        let p = u.five_hour.unwrap();
        assert_eq!(p.utilization, 12.5);
        assert_eq!(p.label("?"), "5h");
        assert_eq!(p.resets_at.unwrap().timestamp(), 1_900_000_000);
        let s = u.seven_day.unwrap();
        assert_eq!(s.label("?"), "7d");
        assert!(s.resets_at.is_some(), "falls back to reset_after_seconds");

        // Free plan: a single 30-day window, secondary null.
        let free = serde_json::json!({ "rate_limit": {
            "primary_window": { "used_percent": 0, "limit_window_seconds": 2_592_000, "reset_at": 1_800_122_207 },
            "secondary_window": null } });
        let u = parse_usage(&free).unwrap();
        assert_eq!(u.five_hour.unwrap().label("5h"), "30d");
        assert!(u.seven_day.is_none());

        assert!(parse_usage(&serde_json::json!({ "detail": "Unauthorized" })).is_none());
    }

    #[test]
    fn names_account_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = CodexPaths { agent_dir: dir.path().join("agent"), accounts_dir: dir.path().join("accts") };
        fs::create_dir_all(&p.accounts_dir).unwrap();
        let f = p.account_file("work");
        fs::write(&f, "{}").unwrap();
        assert_eq!(p.name_for_file(&f).as_deref(), Some("work"));
        assert_eq!(p.name_for_file(&dir.path().join("work.auth.json")), None);
    }
}
