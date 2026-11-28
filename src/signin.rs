//! `pitwall login`'s default: opens F1's sign-in page in a Chrome window
//! on pitwall's own browser profile and, once you have signed in, takes the
//! token from that profile's cookies. Unlike reading a browser's cookie
//! store, this needs no Keychain prompt or Full Disk Access.
//!
//! F1's sign-in page refuses to sign in a browser that has its DevTools
//! port open, so the window opens without one. pitwall watches the
//! profile's history for the window reaching F1 TV (or its cookie database
//! for a new `login-session` cookie), quits the window so the browser saves
//! its cookies, and then reopens the profile headless on a blank page, with
//! the port, to have the browser hand over the decrypted cookie.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::{config, login};

/// F1's sign-in form; once signed in it sends the browser on to F1 TV,
/// which sets the `login-session` cookie.
const SIGN_IN_URL: &str =
    "https://account.formula1.com/#/en/login?redirect=https%3A%2F%2Ff1tv.formula1.com%2F";
const COOKIE: &str = "login-session";
const HOST_SUFFIX: &str = "formula1.com";
/// Where the sign-in page sends the browser once you have signed in.
const F1TV_ORIGIN: &str = "https://f1tv.formula1.com/";
const WAIT: Duration = Duration::from_secs(600);
/// How often to look for the sign-in; the session files are checked this
/// often, the databases (slower to copy, slower to update) every fourth.
const POLL: Duration = Duration::from_millis(250);
/// A browser that exits this soon after starting handed the window to one
/// already running on the profile.
const HANDED_OFF: Duration = Duration::from_secs(3);

/// Browsers that take Chrome's command-line switches, most likely first.
#[cfg(target_os = "macos")]
const BROWSERS: &[&str] = &[
    "Google Chrome.app/Contents/MacOS/Google Chrome",
    "Brave Browser.app/Contents/MacOS/Brave Browser",
    "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "Chromium.app/Contents/MacOS/Chromium",
];
#[cfg(not(target_os = "macos"))]
const BROWSERS: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "brave-browser",
    "microsoft-edge",
];

pub struct Token {
    pub token: String,
    pub expires: DateTime<Utc>,
}

fn find_browser() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let dirs: Vec<PathBuf> = [
        Some(PathBuf::from("/Applications")),
        directories::BaseDirs::new().map(|d| d.home_dir().join("Applications")),
    ]
    .into_iter()
    .flatten()
    .collect();
    #[cfg(not(target_os = "macos"))]
    let dirs: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH")?).collect();
    BROWSERS
        .iter()
        .flat_map(|b| dirs.iter().map(move |d| d.join(b)))
        .find(|p| p.is_file())
}

/// Whether a browser to sign in with is installed.
pub fn available() -> bool {
    find_browser().is_some()
}

/// Opens the sign-in page in a browser window using `profile` and waits
/// until you have signed in. Dropping the future closes the window.
pub async fn sign_in(profile: &Path) -> anyhow::Result<Token> {
    let Some(exe) = find_browser() else {
        bail!("no Chrome, Brave, Edge or Chromium found to sign in with");
    };
    std::fs::create_dir_all(profile).with_context(|| format!("creating {}", profile.display()))?;
    // A cookie the profile already had is not the one we're waiting for.
    let seen = cookie_rows(profile).unwrap_or_default();
    let since = chrome_time(Utc::now());
    let mut window = launch(&exe, profile, &[SIGN_IN_URL])?;
    let res = wait_for_sign_in(&mut window, profile, &seen, since).await;
    // Quitting makes the browser save the cookies it has kept in memory.
    quit(&mut window).await;
    res?;
    read_token(&exe, profile).await
}

fn launch(exe: &Path, profile: &Path, args: &[&str]) -> anyhow::Result<Child> {
    Command::new(exe)
        .kill_on_drop(true)
        .arg(format!("--user-data-dir={}", profile.display()))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            // Keep macOS from asking for Keychain access for this profile.
            "--use-mock-keychain",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))
}

/// Waits until the window has been sent on to F1 TV since `since`, which
/// only happens once you have signed in (F1 sets its cookie just before),
/// or a `login-session` cookie that isn't one of `seen` has reached the
/// profile's cookie database. The browser records the open tab in its
/// session file at once and in its history within ten seconds or so, but
/// may keep cookies in memory for minutes.
async fn wait_for_sign_in(
    window: &mut Child,
    profile: &Path,
    seen: &[Vec<u8>],
    since: i64,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let fresh = || {
        cookie_rows(profile)
            .inspect_err(|e| tracing::debug!("reading the sign-in cookies: {e:#}"))
            .is_ok_and(|rows| rows.iter().any(|r| !seen.contains(r)))
    };
    let mut tick = 0u64;
    loop {
        tokio::time::sleep(POLL).await;
        tick += 1;
        if session_shows_f1tv(profile, since) {
            return Ok(());
        }
        if !tick.is_multiple_of(4) {
            continue;
        }
        if fresh()
            || visited_f1tv(profile, since)
                .inspect_err(|e| tracing::debug!("reading the sign-in history: {e:#}"))
                .unwrap_or(false)
        {
            return Ok(());
        }
        if window.try_wait()?.is_some() {
            // It saves its cookies as it quits.
            if fresh() {
                return Ok(());
            }
            if started.elapsed() < HANDED_OFF {
                bail!(
                    "the browser exited at once; if a pitwall sign-in window is already open, \
                     quit it and try again"
                );
            }
            bail!("the sign-in window was closed before signing in");
        }
        if started.elapsed() > WAIT {
            bail!(
                "gave up waiting for the sign-in after {} minutes",
                WAIT.as_secs() / 60
            );
        }
    }
}

/// Chrome's clock: microseconds since 1601.
fn chrome_time(t: DateTime<Utc>) -> i64 {
    t.timestamp_micros() + 11_644_473_600 * 1_000_000
}

/// Whether a session file the browser started after `since` (Chrome time)
/// has F1 TV open. Each launch starts new files named after the time; they
/// hold the tabs' addresses as plain text. The sign-in page's own address
/// only has F1 TV's percent-encoded, so it doesn't count.
fn session_shows_f1tv(profile: &Path, since: i64) -> bool {
    let Ok(entries) = std::fs::read_dir(profile.join("Default/Sessions")) else {
        return false;
    };
    entries.flatten().any(|e| {
        let name = e.file_name();
        let started = name
            .to_str()
            .and_then(|n| n.strip_prefix("Session_").or(n.strip_prefix("Tabs_")))
            .and_then(|t| t.parse::<i64>().ok());
        started.is_some_and(|t| t >= since)
            && std::fs::read(e.path()).is_ok_and(|b| {
                b.windows(F1TV_ORIGIN.len())
                    .any(|w| w == F1TV_ORIGIN.as_bytes())
            })
    })
}

/// Whether the profile's history has a visit to F1 TV after `since`
/// (Chrome time).
fn visited_f1tv(profile: &Path, since: i64) -> anyhow::Result<bool> {
    let db = profile.join("Default/History");
    if !db.is_file() {
        return Ok(false);
    }
    login::with_db_copy(&db, |conn| {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM visits JOIN urls ON urls.id = visits.url \
             WHERE visits.visit_time > ?1 AND urls.url LIKE ?2)",
            (since, format!("{F1TV_ORIGIN}%")),
            |r| r.get(0),
        )
    })
}

/// The encrypted values of the F1 TV cookies in the profile's cookie
/// database; none if it has no database yet.
fn cookie_rows(profile: &Path) -> anyhow::Result<Vec<Vec<u8>>> {
    let default = profile.join("Default");
    let Some(db) = [default.join("Network/Cookies"), default.join("Cookies")]
        .into_iter()
        .find(|p| p.is_file())
    else {
        return Ok(Vec::new());
    };
    login::with_db_copy(&db, |conn| {
        let mut stmt = conn.prepare(
            "SELECT encrypted_value, value FROM cookies WHERE name = ?1 AND host_key LIKE ?2",
        )?;
        stmt.query_map((COOKIE, format!("%{HOST_SUFFIX}")), |r| {
            // Unencrypted cookies keep their value in `value`.
            let mut v: Vec<u8> = r.get(0)?;
            v.extend(r.get::<_, String>(1)?.into_bytes());
            Ok(v)
        })?
        .collect()
    })
}

/// Asks the browser to quit, so it saves its cookies and doesn't offer to
/// restore the window next time; kills it if it doesn't.
async fn quit(browser: &mut Child) {
    if let Some(pid) = browser.id() {
        // On macOS the browser exits on SIGTERM without saving its cookies;
        // it only saves them when asked to quit as an app, as ⌘Q does. This
        // asks just this process, not any other window of the same browser.
        #[cfg(target_os = "macos")]
        let quit = Command::new("osascript")
            .args([
                "-l",
                "JavaScript",
                "-e",
                &format!(
                    "ObjC.import('AppKit'); \
                     $.NSRunningApplication.runningApplicationWithProcessIdentifier({pid}).terminate"
                ),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        #[cfg(not(target_os = "macos"))]
        let quit = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if let Err(e) = quit {
            tracing::debug!("asking the sign-in browser to quit: {e}");
        }
    }
    if tokio::time::timeout(Duration::from_secs(10), browser.wait())
        .await
        .is_err()
    {
        let _ = browser.kill().await;
    }
}

/// Reopens the profile headless with its DevTools port and takes the
/// newest token from its cookies. Only a blank page is open, so no F1 page
/// sees the port.
async fn read_token(exe: &Path, profile: &Path) -> anyhow::Result<Token> {
    // The browser writes its debugging port here once it is listening.
    let port_file = profile.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&port_file);
    let mut browser = launch(
        exe,
        profile,
        &["--headless=new", "--remote-debugging-port=0", "about:blank"],
    )?;
    let res = async {
        let mut cdp = connect(&mut browser, &port_file).await?;
        let cookies = cdp.call("Storage.getCookies").await?;
        let _ = cdp.call("Browser.close").await;
        newest_token(&cookies, Utc::now())
            .context("signed in, but F1 TV's cookie holds no valid subscription token")
    }
    .await;
    if tokio::time::timeout(Duration::from_secs(5), browser.wait())
        .await
        .is_err()
    {
        let _ = browser.kill().await;
    }
    res
}

async fn connect(browser: &mut Child, port_file: &Path) -> anyhow::Result<Cdp> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let (port, path) = loop {
        if let Some(p) = std::fs::read_to_string(port_file)
            .ok()
            .and_then(|t| parse_port_file(&t))
        {
            break p;
        }
        if browser.try_wait()?.is_some() {
            bail!("the browser exited before it could read the sign-in");
        }
        if Instant::now() > deadline {
            bail!("the browser didn't open its debugging port");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}{path}"))
        .await
        .context("connecting to the browser")?;
    Ok(Cdp { ws, id: 0 })
}

/// `DevToolsActivePort`: the port on the first line, the browser's
/// WebSocket path on the second.
fn parse_port_file(text: &str) -> Option<(u16, String)> {
    let mut lines = text.lines();
    let port = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    path.starts_with('/').then(|| (port, path.to_owned()))
}

/// The unexpired F1 TV token in a `Storage.getCookies` result that expires
/// last.
fn newest_token(cookies: &Value, now: DateTime<Utc>) -> Option<Token> {
    cookies["cookies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| {
            c["name"] == COOKIE
                && c["domain"]
                    .as_str()
                    .is_some_and(|d| d.ends_with(HOST_SUFFIX))
        })
        .filter_map(|c| {
            let token = config::normalise_token(c["value"].as_str()?)?;
            let expires = config::token_expiry(&token)?;
            Some(Token { token, expires })
        })
        .filter(|t| t.expires > now)
        .max_by_key(|t| t.expires)
}

/// A minimal DevTools protocol client: one browser-level call at a time,
/// events ignored.
struct Cdp {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    id: u64,
}

impl Cdp {
    async fn call(&mut self, method: &str) -> anyhow::Result<Value> {
        self.id += 1;
        let msg = json!({ "id": self.id, "method": method, "params": {} });
        self.ws.send(Message::text(msg.to_string())).await?;
        while let Some(msg) = self.ws.next().await {
            let Message::Text(text) = msg? else {
                continue;
            };
            let mut v: Value = serde_json::from_str(text.as_str())?;
            if v["id"] == self.id {
                if let Some(e) = v.get("error") {
                    bail!("{method}: {e}");
                }
                return Ok(v["result"].take());
            }
        }
        bail!("the browser closed while reading the sign-in")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use rusqlite::Connection;

    fn jwt(exp: i64) -> String {
        let e = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.sig",
            e.encode(r#"{"alg":"none"}"#),
            e.encode(format!(r#"{{"exp":{exp}}}"#))
        )
    }

    fn cookie(domain: &str, name: &str, token: &str) -> Value {
        let value = format!("%7B%22data%22%3A%7B%22subscriptionToken%22%3A%22{token}%22%7D%7D");
        json!({ "domain": domain, "name": name, "value": value })
    }

    #[test]
    fn parses_port_file() {
        assert_eq!(
            parse_port_file("51234\n/devtools/browser/abc\n"),
            Some((51234, "/devtools/browser/abc".into()))
        );
        assert_eq!(parse_port_file("51234\n"), None);
        assert_eq!(parse_port_file("x\n/devtools\n"), None);
    }

    #[test]
    fn takes_the_newest_unexpired_token() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let old = jwt(1_800_000_000 + 86400);
        let expired = jwt(1_700_000_000);
        let new = jwt(1_800_000_000 + 4 * 86400);

        let none = json!({ "cookies": [
            cookie(".formula1.com", COOKIE, &expired),
            cookie(".formula1.com", "other", &new),
            cookie("evil.com", COOKIE, &new),
        ] });
        assert!(newest_token(&none, now).is_none());

        let signed_in = json!({ "cookies": [
            cookie(".formula1.com", COOKIE, &old),
            cookie(".formula1.com", COOKIE, &new),
        ] });
        let t = newest_token(&signed_in, now).unwrap();
        assert_eq!(t.token, new);
        assert_eq!(t.expires.timestamp(), 1_800_000_000 + 4 * 86400);
    }

    #[test]
    fn sees_the_window_reach_f1tv() {
        let profile = tempfile::tempdir().unwrap();
        assert!(!visited_f1tv(profile.path(), 0).unwrap());

        let dir = profile.path().join("Default");
        std::fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open(dir.join("History")).unwrap();
        conn.execute_batch(
            "CREATE TABLE urls (id INTEGER PRIMARY KEY, url TEXT);
             CREATE TABLE visits (id INTEGER PRIMARY KEY, url INTEGER, visit_time INTEGER);
             INSERT INTO urls VALUES (1, 'https://account.formula1.com/#/en/login');
             INSERT INTO urls VALUES (2, 'https://f1tv.formula1.com/');
             INSERT INTO visits VALUES (1, 2, 100);
             INSERT INTO visits VALUES (2, 1, 300);",
        )
        .unwrap();
        // Only the visit to F1 TV counts, and only if it's new.
        assert!(visited_f1tv(profile.path(), 50).unwrap());
        assert!(!visited_f1tv(profile.path(), 200).unwrap());
        assert_eq!(
            chrome_time(DateTime::from_timestamp(0, 0).unwrap()),
            11_644_473_600_000_000
        );
    }

    #[test]
    fn sees_f1tv_open_in_a_new_session() {
        let profile = tempfile::tempdir().unwrap();
        assert!(!session_shows_f1tv(profile.path(), 0));

        let dir = profile.path().join("Default/Sessions");
        std::fs::create_dir_all(&dir).unwrap();
        // The sign-in page names F1 TV only percent-encoded.
        std::fs::write(
            dir.join("Session_200"),
            format!("\0\x01{SIGN_IN_URL}\0https://account.formula1.com/#/en/login\0"),
        )
        .unwrap();
        // An earlier sign-in's session.
        std::fs::write(dir.join("Tabs_100"), b"\0https://f1tv.formula1.com/\0").unwrap();
        assert!(!session_shows_f1tv(profile.path(), 150));

        std::fs::write(dir.join("Tabs_200"), b"\0\x07https://f1tv.formula1.com/\0").unwrap();
        assert!(session_shows_f1tv(profile.path(), 150));
        assert!(!session_shows_f1tv(profile.path(), 250));
    }

    #[test]
    fn sees_cookies_appear_in_the_profile() {
        let profile = tempfile::tempdir().unwrap();
        assert!(cookie_rows(profile.path()).unwrap().is_empty());

        let dir = profile.path().join("Default/Network");
        std::fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open(dir.join("Cookies")).unwrap();
        conn.execute_batch(
            "CREATE TABLE cookies (host_key TEXT, name TEXT, value TEXT, encrypted_value BLOB);
             INSERT INTO cookies VALUES ('.formula1.com', 'login-session', '', x'763131aa');
             INSERT INTO cookies VALUES ('.formula1.com', 'other', '', x'763131bb');
             INSERT INTO cookies VALUES ('evil.com', 'login-session', '', x'763131cc');",
        )
        .unwrap();
        assert_eq!(
            cookie_rows(profile.path()).unwrap(),
            vec![b"v11\xaa".to_vec()]
        );
    }
}
