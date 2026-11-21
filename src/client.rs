//! HTTP access to EAB Navigate, authenticated with the browser's session cookie.
//!
//! The cookie comes from `EAB_SESSION` if set, otherwise from Firefox (see `firefox`). When EAB
//! turns it away, we send Firefox to EAB so single sign-on can issue a new one, then pick that up.

use crate::firefox;
use anyhow::{Context, Result, bail};
use reqwest::blocking::{Client, RequestBuilder, Response, multipart};
use reqwest::header::{self, HeaderMap, HeaderValue};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Config {
    pub base_url: String,
    /// `EAB_SESSION`: a cookie copied by hand. Optional when Firefox is used.
    pub session: Option<String>,
    pub user_id: String,
    /// Correct EAB's daylight-saving bug in check-in/out times (see `dst`). On unless EAB_DST_FIX=false.
    pub dst_fix: bool,
    /// Read the session cookie from Firefox and sign in through it. On unless EAB_FIREFOX=false.
    pub firefox: bool,
    /// `EAB_FIREFOX_PROFILE`: read only this profile directory instead of looking for them.
    pub firefox_profile: Option<PathBuf>,
}

impl Config {
    /// Load from environment variables, then `.env` in the working directory, then `.env` in
    /// the config directory.
    pub fn load() -> Result<Self> {
        let mut file = config_dir()
            .map(|d| read_dotenv(&d.join(".env")))
            .unwrap_or_default();
        file.extend(read_dotenv(Path::new(".env")));
        let get = |key: &str| std::env::var(key).ok().or_else(|| file.get(key).cloned());
        Ok(Self {
            base_url: get("EAB_BASE_URL")
                .unwrap_or_else(|| "https://shu.campus.eab.com".into())
                .trim_end_matches('/')
                .to_string(),
            session: get("EAB_SESSION").filter(|v| !v.is_empty()),
            user_id: get("EAB_USER_ID").context("EAB_USER_ID is not set (your EAB user id)")?,
            dst_fix: flag("EAB_DST_FIX", get("EAB_DST_FIX"))?,
            firefox: flag("EAB_FIREFOX", get("EAB_FIREFOX"))?,
            firefox_profile: get("EAB_FIREFOX_PROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        })
    }

    fn host(&self) -> &str {
        let rest = self
            .base_url
            .split_once("://")
            .map_or(&*self.base_url, |(_, r)| r);
        rest.split(['/', ':']).next().unwrap_or(rest)
    }
}

/// An on/off setting that defaults to on.
fn flag(key: &str, value: Option<String>) -> Result<bool> {
    match value.map(|v| v.trim().to_lowercase()).as_deref() {
        None | Some("" | "1" | "true" | "yes" | "on") => Ok(true),
        Some("0" | "false" | "no" | "off") => Ok(false),
        Some(v) => bail!("{key} must be true or false, got {v:?}"),
    }
}

/// Per-user config directory: `%APPDATA%\tutor_appointment_filler` on Windows,
/// `~/Library/Application Support/tutor_appointment_filler` on macOS, and
/// `$XDG_CONFIG_HOME/tutor_appointment_filler` (default `~/.config`) elsewhere.
pub fn config_dir() -> Option<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        env("APPDATA")?
    } else if cfg!(target_os = "macos") {
        env("HOME")?.join("Library/Application Support")
    } else {
        env("XDG_CONFIG_HOME").or_else(|| Some(env("HOME")?.join(".config")))?
    };
    Some(base.join(env!("CARGO_PKG_NAME")))
}

fn read_dotenv(path: &Path) -> HashMap<String, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        .collect()
}

/// How long to wait for a sign-in in Firefox to produce a new cookie. Long enough to type a
/// password and approve a two-factor prompt.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Firefox saves its session file about every 15 seconds, so there's no point polling faster.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub struct Eab {
    http: Client,
    pub config: Config,
    /// The cookie in use; `None` until the first request looks one up.
    session: Mutex<Option<String>>,
    /// Cookies EAB has turned away, so a sign-in waits for a different one.
    rejected: Mutex<Vec<String>>,
    /// Progress messages during a sign-in (stderr by default; the TUI shows them in its status line).
    notify: Box<dyn Fn(&str) + Send>,
}

impl Eab {
    pub fn new(config: Config) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Requested-With",
            HeaderValue::from_static("XMLHttpRequest"),
        );
        let http = Client::builder()
            .default_headers(headers)
            .user_agent(concat!(
                "tutor_appointment_filler/",
                env!("CARGO_PKG_VERSION")
            ))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            http,
            config,
            session: Mutex::new(None),
            rejected: Mutex::new(Vec::new()),
            notify: Box::new(|msg| eprintln!("{msg}")),
        })
    }

    /// Send sign-in progress messages somewhere other than stderr.
    pub fn on_notice(&mut self, f: impl Fn(&str) + Send + 'static) {
        self.notify = Box::new(f);
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.config.base_url, path)
    }

    pub fn get_html(&self, path: &str, query: &[(&str, String)]) -> Result<String> {
        let resp = self.send(path, true, |http| {
            http.get(self.url(path))
                .query(query)
                .header(header::ACCEPT, "text/html, */*; q=0.01")
        })?;
        Ok(resp.text()?)
    }

    /// Never retried: a form's CSRF token belongs to the session it was fetched with, and a
    /// summary must not be filed twice.
    pub fn post_multipart(
        &self,
        path: &str,
        csrf: &str,
        fields: &[(String, String)],
    ) -> Result<serde_json::Value> {
        let resp = self.send(path, false, |http| {
            let form = fields.iter().fold(multipart::Form::new(), |f, (k, v)| {
                f.text(k.clone(), v.clone())
            });
            http.post(self.url(path))
                .header(
                    header::ACCEPT,
                    "application/json, text/javascript, */*; q=0.01",
                )
                .header("X-CSRF-Token", csrf)
                .header(header::ORIGIN, &self.config.base_url)
                .header(header::REFERER, self.url("/home/staff"))
                .multipart(form)
        })?;
        let text = resp.text()?;
        serde_json::from_str(&text).with_context(|| format!("non-JSON response: {text}"))
    }

    /// Send a request with the session cookie. A redirect means EAB rejected the cookie: sign in
    /// again, then (if `retry`) send the request once more.
    fn send(
        &self,
        path: &str,
        retry: bool,
        build: impl Fn(&Client) -> RequestBuilder,
    ) -> Result<Response> {
        let cookie = self.session()?;
        let resp = self.send_with(&cookie, path, &build)?;
        if !resp.status().is_redirection() {
            return check(resp, path);
        }
        self.reject(&cookie);
        self.sign_in()?;
        if !retry {
            bail!(
                "your EAB session had expired, so nothing was sent. You're signed in again; try once more"
            );
        }
        let cookie = self.session()?;
        check(self.send_with(&cookie, path, &build)?, path)
    }

    fn send_with(
        &self,
        cookie: &str,
        path: &str,
        build: &impl Fn(&Client) -> RequestBuilder,
    ) -> Result<Response> {
        let resp = build(&self.http)
            .header(header::COOKIE, format!("{}={cookie}", firefox::COOKIE))
            .send()
            .with_context(|| format!("request to {path}"))?;
        if resp.status().is_success() {
            self.keep_replacement(&resp);
        }
        Ok(resp)
    }

    /// EAB may hand back a new cookie on any response; use it from then on, as a browser would.
    fn keep_replacement(&self, resp: &Response) {
        for value in resp.headers().get_all(header::SET_COOKIE) {
            let Ok(value) = value.to_str() else { continue };
            let mut parts = value.split(';').map(str::trim);
            let Some((name, cookie)) = parts.next().and_then(|p| p.split_once('=')) else {
                continue;
            };
            let deleting = parts.any(|a| a.eq_ignore_ascii_case("max-age=0"));
            if name == firefox::COOKIE && !cookie.is_empty() && !deleting {
                *self.session.lock().unwrap() = Some(cookie.to_string());
            }
        }
    }

    /// The cookie to send: the one in use, else `EAB_SESSION`, else Firefox's, else a new sign-in.
    fn session(&self) -> Result<String> {
        if let Some(cookie) = self.session.lock().unwrap().clone() {
            return Ok(cookie);
        }
        let skip = self.rejected.lock().unwrap().clone();
        let found = (self.config.session.clone())
            .filter(|c| !skip.contains(c))
            .or_else(|| firefox::find_cookie(&self.profiles(), self.config.host(), &skip));
        match found {
            Some(cookie) => {
                *self.session.lock().unwrap() = Some(cookie.clone());
                Ok(cookie)
            }
            None => self.sign_in(),
        }
    }

    fn reject(&self, cookie: &str) {
        self.rejected.lock().unwrap().push(cookie.to_string());
        let mut current = self.session.lock().unwrap();
        if current.as_deref() == Some(cookie) {
            *current = None;
        }
    }

    fn profiles(&self) -> Vec<PathBuf> {
        if !self.config.firefox {
            return Vec::new();
        }
        firefox::profiles(self.config.firefox_profile.as_deref())
    }

    /// Get a working cookie from Firefox: one it already has, or else open EAB in Firefox (single
    /// sign-on usually goes straight through) and wait for the new cookie to show up.
    fn sign_in(&self) -> Result<String> {
        let profiles = self.profiles();
        if profiles.is_empty() {
            bail!(
                "no working EAB session. Log in to EAB in Firefox, or copy a fresh _campus_session cookie into EAB_SESSION (see the README)"
            );
        }
        if let Some(cookie) = self.try_firefox(&profiles)? {
            return Ok(cookie);
        }

        (self.notify)(
            "EAB session expired; opening EAB in Firefox. If it asks you to log in, do that there…",
        );
        firefox::open(&self.config.base_url)?;
        let started = Instant::now();
        let mut nudged = false;
        while started.elapsed() < SIGN_IN_TIMEOUT {
            std::thread::sleep(POLL_INTERVAL);
            if let Some(cookie) = self.try_firefox(&profiles)? {
                (self.notify)("Signed in to EAB");
                return Ok(cookie);
            }
            if !nudged && started.elapsed() > Duration::from_secs(30) {
                (self.notify)("Still waiting: finish logging in to EAB in Firefox…");
                nudged = true;
            }
        }
        bail!(
            "gave up after {} minutes waiting for an EAB sign-in in Firefox. Sign in there (not in a private window) and try again",
            SIGN_IN_TIMEOUT.as_secs() / 60
        )
    }

    /// Try each cookie Firefox has that EAB hasn't already rejected, and keep the first that works.
    /// Partway through a sign-in, Firefox can hold a new cookie that isn't logged in yet.
    fn try_firefox(&self, profiles: &[PathBuf]) -> Result<Option<String>> {
        loop {
            let skip = self.rejected.lock().unwrap().clone();
            let Some(cookie) = firefox::find_cookie(profiles, self.config.host(), &skip) else {
                return Ok(None);
            };
            if self.works(&cookie)? {
                // `works` may already have stored a replacement EAB handed back; that one is newer.
                let mut current = self.session.lock().unwrap();
                return Ok(Some(current.get_or_insert(cookie).clone()));
            }
            self.rejected.lock().unwrap().push(cookie);
        }
    }

    /// Whether EAB accepts `cookie`, checked with the first page of the appointments grid.
    fn works(&self, cookie: &str) -> Result<bool> {
        let path = "/gridzilla/homes/recent_appointments_grid";
        let resp = self.send_with(cookie, path, &|http: &Client| {
            http.get(self.url(path))
                .query(&[("id", self.config.user_id.as_str()), ("page", "1")])
                .header(header::ACCEPT, "text/html, */*; q=0.01")
        })?;
        Ok(resp.status().is_success())
    }
}

/// Fail on non-2xx responses. Redirects aren't followed: they almost always mean the session
/// expired and EAB is sending us to the login page. `send` handles the first one.
fn check(resp: Response, path: &str) -> Result<Response> {
    let status = resp.status();
    if status.is_redirection() {
        bail!(
            "{path} redirected (HTTP {status}) even with a fresh session; EAB may be down or this page may have moved"
        );
    }
    if !status.is_success() {
        let body = resp.text().unwrap_or_default();
        bail!(
            "{path} failed with HTTP {status}: {}",
            body.chars().take(500).collect::<String>()
        );
    }
    Ok(resp)
}
