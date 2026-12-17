//! Sign a ChatGPT account in for pi's `openai-codex` provider — a port of pi's
//! own flows (`pi-ai/dist/auth/oauth/openai-codex.js`), so the credential we
//! write is exactly what `/login openai-codex` would have written:
//!
//!   * **Browser** (default on a desktop): PKCE against auth.openai.com with a
//!     loopback callback on 127.0.0.1:1455. If the port is taken (the Codex app
//!     shares it) or the browser is on another machine, paste the redirect URL.
//!   * **Device code** (default over SSH / headless, e.g. the box): show a code
//!     to enter at auth.openai.com/codex/device and poll until it's approved.
//!
//! Also the refresh grant, used to read usage for accounts pi isn't refreshing.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::codex::{b64url_encode, random_bytes, Credential};
use crate::http;

/// The public OAuth client pi (and the Codex CLI) sign in with.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const CALLBACK_ADDR: &str = "127.0.0.1:1455";
const CALLBACK_PATH: &str = "/auth/callback";
const DEVICE_USER_CODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const DEVICE_VERIFICATION_URI: &str = "https://auth.openai.com/codex/device";
const DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
const SCOPE: &str = "openid profile email offline_access";
/// pi identifies itself as the originator; we're signing in *for* pi.
const ORIGINATOR: &str = "pi";

const BROWSER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEVICE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Browser,
    DeviceCode,
}

impl Method {
    /// Device code when there's plainly no local browser (an SSH session, or
    /// Linux with no display); browser otherwise.
    pub fn default_for_env() -> Method {
        let ssh = std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some();
        let headless_linux = cfg!(target_os = "linux")
            && std::env::var_os("DISPLAY").is_none()
            && std::env::var_os("WAYLAND_DISPLAY").is_none();
        if ssh || headless_linux {
            Method::DeviceCode
        } else {
            Method::Browser
        }
    }
}

/// Run a login. Talks to the user on stderr (and reads stdin for the paste
/// fallback), so call it with the terminal in normal (cooked) mode.
pub fn login(method: Method) -> Result<Credential, String> {
    match method {
        Method::Browser => login_browser(),
        Method::DeviceCode => login_device_code(),
    }
}

/// Exchange a refresh token for a new credential. The old refresh token is
/// spent on success — persist the result before doing anything else.
pub fn refresh(refresh_token: &str) -> Result<Credential, String> {
    let resp = http::post_form(
        TOKEN_URL,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
        ],
        15,
    )
    .ok_or("token refresh: network error")?;
    credential_from_token_response(&resp, "refresh")
}

// ---- browser (PKCE + loopback) ----------------------------------------------

struct Pkce {
    verifier: String,
    challenge: String,
    state: String,
}

fn pkce() -> Result<Pkce, String> {
    let rnd = |n| random_bytes(n).map_err(|e| format!("no randomness: {e}"));
    let verifier = b64url_encode(&rnd(32)?);
    let challenge = b64url_encode(&Sha256::digest(verifier.as_bytes()));
    let state = rnd(16)?.iter().map(|b| format!("{b:02x}")).collect();
    Ok(Pkce { verifier, challenge, state })
}

fn authorize_url(p: &Pkce) -> String {
    let params = [
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT_URI),
        ("scope", SCOPE),
        ("code_challenge", p.challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("state", p.state.as_str()),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", ORIGINATOR),
    ];
    let q: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{k}={}", http::url_encode(v)))
        .collect();
    format!("{AUTHORIZE_URL}?{}", q.join("&"))
}

enum Arrival {
    Callback(String),
    Pasted(String),
}

fn login_browser() -> Result<Credential, String> {
    let p = pkce()?;
    let url = authorize_url(&p);
    let (tx, rx) = mpsc::channel::<Arrival>();

    // Loopback listener. Optional: when 1455 is busy we still have the paste path.
    let listening = match TcpListener::bind(CALLBACK_ADDR) {
        Ok(listener) => {
            let tx = tx.clone();
            let state = p.state.clone();
            std::thread::spawn(move || serve_callback(listener, &state, tx));
            true
        }
        Err(_) => false,
    };

    eprintln!("Sign in to ChatGPT in your browser:\n\n  {url}\n");
    open_browser(&url);
    if listening {
        eprintln!("Waiting for the browser… (or paste the final redirect URL / code here, Ctrl-C to cancel)");
    } else {
        eprintln!(
            "Port 1455 is busy, so the browser can't hand the code back automatically.\n\
             After approving, copy the URL the browser lands on (localhost:1455/…) and paste it here:"
        );
    }

    // Paste fallback on stdin.
    std::thread::spawn(move || {
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_ok() && !line.trim().is_empty() {
            let _ = tx.send(Arrival::Pasted(line));
        }
    });

    let code = match rx.recv_timeout(BROWSER_TIMEOUT) {
        Ok(Arrival::Callback(code)) => code,
        Ok(Arrival::Pasted(input)) => {
            let (code, state) = parse_authorization_input(&input);
            if state.as_deref().is_some_and(|s| s != p.state) {
                return Err("state mismatch — that URL is from a different sign-in attempt".into());
            }
            code.ok_or("no authorization code in what was pasted")?
        }
        Err(_) => return Err("timed out waiting for the browser sign-in".into()),
    };
    exchange_code(&code, &p.verifier, REDIRECT_URI)
}

/// Accept connections until a callback with the right state arrives.
fn serve_callback(listener: TcpListener, state: &str, tx: mpsc::Sender<Arrival>) {
    for stream in listener.incoming().flatten() {
        if let Some(code) = handle_callback(stream, state) {
            let _ = tx.send(Arrival::Callback(code));
            return;
        }
    }
}

fn handle_callback(mut stream: TcpStream, state: &str) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut request_line = String::new();
    BufReader::new(&stream).read_line(&mut request_line).ok()?;
    // "GET /auth/callback?code=…&state=… HTTP/1.1"
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let params = http::parse_query(query);
    let get = |k: &str| params.iter().find(|(pk, _)| pk == k).map(|(_, v)| v.clone());

    let (status, body, code) = if path != CALLBACK_PATH {
        ("404 Not Found", "Not found.", None)
    } else if get("state").as_deref() != Some(state) {
        ("400 Bad Request", "State mismatch — please retry the sign-in.", None)
    } else if let Some(code) = get("code").filter(|c| !c.is_empty()) {
        ("200 OK", "Signed in to ChatGPT. You can close this tab and return to the terminal.", Some(code))
    } else {
        let err = get("error_description").or_else(|| get("error")).unwrap_or_else(|| "missing code".into());
        ("400 Bad Request", if err.is_empty() { "Sign-in failed." } else { "Sign-in failed — see the terminal." }, None)
    };
    let html = format!("<!doctype html><meta charset=utf-8><title>accts-switcher</title><p style=\"font:16px system-ui;margin:3em\">{body}</p>");
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    code
}

/// Accept a full redirect URL, `code#state`, a `code=…&state=…` query, or a bare
/// code — the same inputs pi accepts.
fn parse_authorization_input(input: &str) -> (Option<String>, Option<String>) {
    let v = input.trim();
    if v.is_empty() {
        return (None, None);
    }
    let from_query = |q: &str| {
        let params = http::parse_query(q);
        let get = |k: &str| params.iter().find(|(pk, _)| pk == k).map(|(_, v)| v.clone());
        (get("code"), get("state"))
    };
    if v.contains("://") {
        let q = v.split_once('?').map(|(_, q)| q).unwrap_or("");
        let q = q.split('#').next().unwrap_or(q);
        return from_query(q);
    }
    if let Some((code, state)) = v.split_once('#') {
        return (Some(code.to_string()), Some(state.to_string()));
    }
    if v.contains("code=") {
        return from_query(v);
    }
    (Some(v.to_string()), None)
}

fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn exchange_code(code: &str, verifier: &str, redirect_uri: &str) -> Result<Credential, String> {
    let resp = http::post_form(
        TOKEN_URL,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
        ],
        20,
    )
    .ok_or("token exchange: network error")?;
    credential_from_token_response(&resp, "exchange")
}

fn credential_from_token_response(resp: &http::Response, op: &str) -> Result<Credential, String> {
    if !resp.ok() {
        return Err(format!("token {op} failed ({}): {}", resp.status, error_summary(resp)));
    }
    let j = resp.json().ok_or_else(|| format!("token {op}: response wasn't JSON"))?;
    let access = j.get("access_token").and_then(|v| v.as_str());
    let refresh = j.get("refresh_token").and_then(|v| v.as_str());
    let expires_in = j.get("expires_in").and_then(|v| v.as_i64());
    match (access, refresh, expires_in) {
        (Some(a), Some(r), Some(e)) => Credential::from_tokens(a.into(), r.into(), e)
            .ok_or_else(|| format!("token {op}: no ChatGPT account id in the access token")),
        _ => Err(format!("token {op}: response missing access_token/refresh_token/expires_in")),
    }
}

/// A short, token-free description of an error response.
fn error_summary(resp: &http::Response) -> String {
    if let Some(j) = resp.json() {
        let pick = |p: &str| j.pointer(p).and_then(|v| v.as_str()).map(str::to_string);
        if let Some(s) = pick("/error_description")
            .or_else(|| pick("/error/message"))
            .or_else(|| pick("/error/code"))
            .or_else(|| pick("/error"))
        {
            return s;
        }
    }
    resp.text().chars().take(200).collect()
}

// ---- device code --------------------------------------------------------------

fn login_device_code() -> Result<Credential, String> {
    let resp = http::post_json(DEVICE_USER_CODE_URL, &serde_json::json!({ "client_id": CLIENT_ID }), 15)
        .ok_or("device code request: network error")?;
    if resp.status == 404 {
        return Err("device code sign-in isn't enabled for this account/server — use the browser flow".into());
    }
    if !resp.ok() {
        return Err(format!("device code request failed ({}): {}", resp.status, error_summary(&resp)));
    }
    let j = resp.json().ok_or("device code: response wasn't JSON")?;
    let device_auth_id = j.get("device_auth_id").and_then(|v| v.as_str()).ok_or("device code: no device_auth_id")?;
    let user_code = j.get("user_code").and_then(|v| v.as_str()).ok_or("device code: no user_code")?;
    let mut interval = match j.get("interval") {
        Some(serde_json::Value::String(s)) => s.trim().parse().unwrap_or(5),
        Some(v) => v.as_u64().unwrap_or(5),
        None => 5,
    }
    .max(1);

    eprintln!(
        "Sign in to ChatGPT from any browser:\n\n  1. Open  {DEVICE_VERIFICATION_URI}\n  2. Enter {user_code}\n\n\
         Waiting for approval… (Ctrl-C to cancel)"
    );

    let deadline = Instant::now() + DEVICE_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return Err("timed out waiting for the device code to be approved".into());
        }
        std::thread::sleep(Duration::from_secs(interval));
        let Some(resp) = http::post_json(
            DEVICE_TOKEN_URL,
            &serde_json::json!({ "device_auth_id": device_auth_id, "user_code": user_code }),
            15,
        ) else {
            continue; // transient network error: keep polling
        };
        if resp.ok() {
            let j = resp.json().ok_or("device auth: response wasn't JSON")?;
            let code = j.get("authorization_code").and_then(|v| v.as_str());
            let verifier = j.get("code_verifier").and_then(|v| v.as_str());
            return match (code, verifier) {
                (Some(c), Some(v)) => exchange_code(c, v, DEVICE_REDIRECT_URI),
                _ => Err("device auth: response missing authorization_code/code_verifier".into()),
            };
        }
        if resp.status == 403 || resp.status == 404 {
            continue; // not approved yet
        }
        let code = resp.json().and_then(|j| {
            let e = j.get("error")?;
            e.get("code").or(Some(e)).and_then(|v| v.as_str()).map(str::to_string)
        });
        match code.as_deref() {
            Some("deviceauth_authorization_pending") => continue,
            Some("slow_down") => interval += 5,
            _ => return Err(format!("device auth failed ({}): {}", resp.status, error_summary(&resp))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_s256_of_the_verifier() {
        let p = pkce().unwrap();
        assert_eq!(p.verifier.len(), 43); // 32 bytes, unpadded base64url
        assert_eq!(p.challenge, b64url_encode(&Sha256::digest(p.verifier.as_bytes())));
        assert_eq!(p.state.len(), 32);
        assert_ne!(pkce().unwrap().verifier, p.verifier);
    }

    #[test]
    fn authorize_url_carries_pis_parameters() {
        let p = Pkce { verifier: "v".into(), challenge: "ch".into(), state: "st".into() };
        let url = authorize_url(&p);
        assert!(url.starts_with("https://auth.openai.com/oauth/authorize?response_type=code&"));
        for needle in [
            "client_id=app_EMoamEEZ73f0CkXaXp7hrann",
            "redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback",
            "scope=openid%20profile%20email%20offline_access",
            "code_challenge=ch",
            "code_challenge_method=S256",
            "state=st",
            "codex_cli_simplified_flow=true",
            "originator=pi",
        ] {
            assert!(url.contains(needle), "{needle} missing from {url}");
        }
    }

    #[test]
    fn parses_pasted_authorization_input() {
        assert_eq!(
            parse_authorization_input("http://localhost:1455/auth/callback?code=abc&state=xyz\n"),
            (Some("abc".into()), Some("xyz".into()))
        );
        assert_eq!(parse_authorization_input("abc#xyz"), (Some("abc".into()), Some("xyz".into())));
        assert_eq!(parse_authorization_input("code=abc&state=xyz"), (Some("abc".into()), Some("xyz".into())));
        assert_eq!(parse_authorization_input("  abc "), (Some("abc".into()), None));
        assert_eq!(parse_authorization_input(""), (None, None));
    }

    #[test]
    fn callback_server_checks_state_and_path() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || serve_callback(listener, "good", tx));

        let hit = |path: &str| {
            let mut s = TcpStream::connect(addr).unwrap();
            write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut resp = String::new();
            let _ = std::io::Read::read_to_string(&mut s, &mut resp);
            resp
        };
        assert!(hit("/favicon.ico").starts_with("HTTP/1.1 404"));
        assert!(hit("/auth/callback?code=c1&state=bad").starts_with("HTTP/1.1 400"));
        assert!(rx.try_recv().is_err(), "wrong state must not complete the flow");
        assert!(hit("/auth/callback?code=c2&state=good").starts_with("HTTP/1.1 200"));
        match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            Arrival::Callback(code) => assert_eq!(code, "c2"),
            Arrival::Pasted(_) => panic!("expected callback"),
        }
    }

    #[test]
    fn token_response_becomes_a_pi_credential() {
        let access = crate::codex::tests::fake_access_token("a@b.co", "plus", "acct-7");
        let body = serde_json::json!({ "access_token": access, "refresh_token": "r1", "expires_in": 3600 });
        let resp = http::Response { status: 200, body: body.to_string().into_bytes() };
        let c = credential_from_token_response(&resp, "exchange").unwrap();
        assert_eq!(c.account_id, "acct-7");
        assert_eq!(c.refresh, "r1");
        assert_eq!(c.kind, "oauth");

        let err = http::Response { status: 400, body: br#"{"error":"invalid_grant","error_description":"refresh token reused"}"#.to_vec() };
        assert!(credential_from_token_response(&err, "refresh").unwrap_err().contains("refresh token reused"));
    }
}
