//! Reading the EAB session cookie out of Firefox, and sending Firefox to EAB to sign in again.
//!
//! `_campus_session` is a session cookie (no expiry date), so Firefox never writes it to
//! `cookies.sqlite`. It does keep it in its session-restore file,
//! `sessionstore-backups/recovery.jsonlz4`, which it rewrites every 15 seconds or so while it
//! runs. That file is LZ4-compressed JSON, not encrypted, so we read the cookie from there.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

pub const COOKIE: &str = "_campus_session";

/// Firefox profile directories to read: just `only` if given, else every profile listed in a
/// `profiles.ini` in the usual install locations.
pub fn profiles(only: Option<&Path>) -> Vec<PathBuf> {
    if let Some(p) = only {
        return vec![p.to_path_buf()];
    }
    let mut out = Vec::new();
    for root in roots() {
        let Ok(ini) = std::fs::read_to_string(root.join("profiles.ini")) else {
            continue;
        };
        for (path, relative) in parse_profiles_ini(&ini) {
            let path = if relative { root.join(path) } else { path };
            if !out.contains(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// Where Firefox keeps `profiles.ini`. On Linux that's `~/.config/mozilla/firefox` for newer
/// versions, `~/.mozilla/firefox` for older ones, plus the Flatpak and Snap sandboxes.
fn roots() -> Vec<PathBuf> {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let Some(home) = env("HOME").or_else(|| env("USERPROFILE")) else {
        return Vec::new();
    };
    if cfg!(windows) {
        env("APPDATA")
            .map(|d| vec![d.join("Mozilla").join("Firefox")])
            .unwrap_or_default()
    } else if cfg!(target_os = "macos") {
        vec![home.join("Library/Application Support/Firefox")]
    } else {
        let config = env("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        vec![
            config.join("mozilla/firefox"),
            home.join(".mozilla/firefox"),
            home.join(".var/app/org.mozilla.firefox/config/mozilla/firefox"),
            home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
            home.join("snap/firefox/common/.mozilla/firefox"),
        ]
    }
}

/// `(Path, IsRelative)` for each `[ProfileN]` section.
fn parse_profiles_ini(ini: &str) -> Vec<(PathBuf, bool)> {
    let mut out = Vec::new();
    let mut current: Option<(Option<String>, bool)> = None;
    let mut flush = |current: &mut Option<(Option<String>, bool)>| {
        if let Some((Some(path), relative)) = current.take() {
            out.push((PathBuf::from(path), relative));
        }
    };
    for line in ini.lines().map(str::trim) {
        if line.starts_with('[') {
            flush(&mut current);
            if line.starts_with("[Profile") {
                current = Some((None, true));
            }
        } else if let Some((path, relative)) = &mut current
            && let Some((k, v)) = line.split_once('=')
        {
            match k.trim() {
                "Path" => *path = Some(v.trim().to_string()),
                "IsRelative" => *relative = v.trim() != "0",
                _ => {}
            }
        }
    }
    flush(&mut current);
    out
}

/// The most recently saved `_campus_session` cookie for `host` across `profiles`, skipping any
/// value in `skip`. Unreadable files are ignored: Firefox may be mid-write, or not installed.
pub fn find_cookie(profiles: &[PathBuf], host: &str, skip: &[String]) -> Option<String> {
    let mut found: Vec<(SystemTime, String)> = Vec::new();
    for profile in profiles {
        // recovery.jsonlz4 while Firefox runs; sessionstore.jsonlz4 is written when it quits.
        for file in [
            profile
                .join("sessionstore-backups")
                .join("recovery.jsonlz4"),
            profile.join("sessionstore.jsonlz4"),
        ] {
            let Ok(modified) = std::fs::metadata(&file).and_then(|m| m.modified()) else {
                continue;
            };
            let Ok(store) = read_session_store(&file) else {
                continue;
            };
            if let Some(value) = cookie_in(&store, host)
                && !skip.contains(&value)
            {
                found.push((modified, value));
            }
        }
    }
    found.into_iter().max_by_key(|(t, _)| *t).map(|(_, v)| v)
}

fn read_session_store(path: &Path) -> Result<Value> {
    let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let json = decode_mozlz4(&raw).with_context(|| format!("decoding {}", path.display()))?;
    Ok(serde_json::from_slice(&json)?)
}

/// Firefox's `.jsonlz4` format: the magic `mozLz40\0`, then a 4-byte little-endian length,
/// then one LZ4 block.
fn decode_mozlz4(raw: &[u8]) -> Result<Vec<u8>> {
    let Some(body) = raw.strip_prefix(b"mozLz40\0") else {
        bail!("not a mozLz4 file");
    };
    Ok(lz4_flex::block::decompress_size_prepended(body)?)
}

/// The session cookie for `host` in a parsed session store, preferring the normal (non-container)
/// one if container tabs have their own.
fn cookie_in(store: &Value, host: &str) -> Option<String> {
    let cookies = store.get("cookies")?.as_array()?;
    let mut matches: Vec<_> = cookies
        .iter()
        .filter(|c| c["name"] == COOKIE && host_matches(c["host"].as_str().unwrap_or(""), host))
        .filter_map(|c| {
            let value = c["value"].as_str().filter(|v| !v.is_empty())?;
            let container = c["originAttributes"]["userContextId"].as_u64().unwrap_or(0);
            Some((container, value.to_string()))
        })
        .collect();
    matches.sort_by_key(|(container, _)| *container != 0);
    matches.into_iter().next().map(|(_, v)| v)
}

/// Whether a cookie saved for `cookie_host` (`example.com` or `.example.com`) is sent to `host`.
fn host_matches(cookie_host: &str, host: &str) -> bool {
    let domain = cookie_host.trim_start_matches('.');
    !domain.is_empty()
        && (host.eq_ignore_ascii_case(domain)
            || host
                .to_ascii_lowercase()
                .ends_with(&format!(".{}", domain.to_ascii_lowercase())))
}

/// Open `url` in Firefox (in a new tab if it's already running). Its output is discarded so it
/// can't scribble over the TUI.
pub fn open(url: &str) -> Result<()> {
    let mut cmd = if cfg!(windows) {
        // `start` finds Firefox through its App Paths registration; the "" is the window title.
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", "firefox", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.args(["-a", "Firefox", url]);
        c
    } else {
        let mut c = Command::new("firefox");
        c.arg(url);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // If this launches Firefox (rather than handing the URL to a running one), keep it out of our
    // process group so Ctrl-C in the terminal doesn't take it down too.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .spawn()
        .context("couldn't start Firefox (is it installed and on your PATH?)")?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_mozlz4() {
        let mut raw = b"mozLz40\0".to_vec();
        raw.extend(lz4_flex::block::compress_prepend_size(b"{\"cookies\":[]}"));
        assert_eq!(decode_mozlz4(&raw).unwrap(), b"{\"cookies\":[]}");
        assert!(decode_mozlz4(b"{\"cookies\":[]}").is_err());
    }

    #[test]
    fn finds_cookie_for_host() {
        let store = json!({"cookies": [
            {"host": "other.campus.eab.com", "name": COOKIE, "value": "wrong-site"},
            {"host": "shu.campus.eab.com", "name": "_other", "value": "wrong-name"},
            {"host": "shu.campus.eab.com", "name": COOKIE, "value": "container",
             "originAttributes": {"userContextId": 2}},
            {"host": "shu.campus.eab.com", "name": COOKIE, "value": "right",
             "originAttributes": {"userContextId": 0}},
        ]});
        assert_eq!(
            cookie_in(&store, "shu.campus.eab.com").as_deref(),
            Some("right")
        );
        assert_eq!(cookie_in(&store, "nope.example.com"), None);
        assert_eq!(cookie_in(&json!({}), "shu.campus.eab.com"), None);
    }

    #[test]
    fn domain_cookies_match_subdomains() {
        assert!(host_matches(".campus.eab.com", "shu.campus.eab.com"));
        assert!(host_matches("shu.campus.eab.com", "SHU.campus.eab.com"));
        assert!(!host_matches("u.campus.eab.com", "shu.campus.eab.com"));
        assert!(!host_matches(".", "shu.campus.eab.com"));
    }

    #[test]
    fn reads_profiles_ini() {
        let ini = "[General]\nStartWithLastProfile=1\n\n\
                   [Profile1]\nName=work\nIsRelative=0\nPath=/abs/work\n\n\
                   [Install4F96D1932A9F858E]\nDefault=Profiles/abc.default\n\n\
                   [Profile0]\nName=default\nIsRelative=1\nPath=Profiles/abc.default\nDefault=1\n";
        assert_eq!(
            parse_profiles_ini(ini),
            vec![
                (PathBuf::from("/abs/work"), false),
                (PathBuf::from("Profiles/abc.default"), true),
            ]
        );
    }

    #[test]
    fn find_cookie_reads_session_files_and_skips_rejected() {
        let dir = std::env::temp_dir().join(format!("taf-firefox-test-{}", std::process::id()));
        let backups = dir.join("sessionstore-backups");
        std::fs::create_dir_all(&backups).unwrap();
        let store =
            json!({"cookies": [{"host": "shu.campus.eab.com", "name": COOKIE, "value": "abc"}]});
        let mut raw = b"mozLz40\0".to_vec();
        raw.extend(lz4_flex::block::compress_prepend_size(
            store.to_string().as_bytes(),
        ));
        std::fs::write(backups.join("recovery.jsonlz4"), raw).unwrap();

        let profiles = [dir.clone()];
        let host = "shu.campus.eab.com";
        assert_eq!(find_cookie(&profiles, host, &[]).as_deref(), Some("abc"));
        assert_eq!(find_cookie(&profiles, host, &["abc".into()]), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
