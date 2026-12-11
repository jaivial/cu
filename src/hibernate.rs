//! Wake the tabs a memory governor hibernated to `about:blank`.
//!
//! A lean browser for agents parks idle background tabs as `about:blank` and
//! brings them back when someone uses them: that is what takes a 12-tab
//! workload from ~460 MB to ~150 MB. slimium's governor (see its
//! docs/GOVERNOR.md) parks the tab, remembers its history entry, its scroll
//! position and its URL, and writes them to
//!
//! ```text
//! <profile>/.slimium-hibernated      # one line per parked page
//! <targetId> <entryId> <scrollX> <scrollY> <url>\t<title>
//! ```
//!
//! It restores a tab by itself when a *slimium* session attaches to it. cu is
//! not a slimium session -- it talks raw DevTools -- so without this module
//! cu's first command on a parked tab would read a blank page: a snapshot
//! with no refs, an empty text, a click on nothing. A command on a tab that
//! the file lists restores it first (`Page.navigateToHistoryEntry`, then the
//! scroll position), exactly the way slimium's own CLI does, and takes the
//! line out so it happens once.
//!
//! Nothing here runs for a browser that keeps no such file: it is one `stat`
//! per command, on a path cu already knows.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::server::Tab;

/// Remember which profile the browser runs on, so [`wake`] knows where to
/// look. Called once, at launch.
pub fn remember_profile(path: &Path) {
    PROFILE_SET.get_or_init(|| path.to_path_buf());
}

static PROFILE_SET: OnceLock<PathBuf> = OnceLock::new();

fn marker() -> Option<PathBuf> {
    let dir = PROFILE_SET.get()?;
    Some(dir.join(".slimium-hibernated"))
}

/// Whether `target` is listed in the marker, and its saved state if so.
fn parked_line(target: &str) -> Option<(i64, i64, i64)> {
    let path = marker()?;
    let body = std::fs::read_to_string(&path).ok()?;
    for line in body.lines() {
        let mut parts = line.splitn(2, ' ');
        if parts.next()? != target {
            continue;
        }
        let rest = parts.next().unwrap_or_default();
        let mut fields = rest.split_whitespace();
        let entry: i64 = fields.next()?.parse().ok()?;
        let x: i64 = fields.next().unwrap_or("0").parse().unwrap_or(0);
        let y: i64 = fields.next().unwrap_or("0").parse().unwrap_or(0);
        return Some((entry, x, y));
    }
    None
}

/// Take `target` out of the marker file, keeping every other line.
fn forget(target: &str) {
    let Some(path) = marker() else { return };
    let Ok(body) = std::fs::read_to_string(&path) else {
        return;
    };
    let kept: Vec<&str> = body
        .lines()
        .filter(|line| line.split(' ').next() != Some(target))
        .collect();
    if kept.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        // Atomic, like slimium's own writes: a reader never sees a short file.
        let tmp = path.with_extension(format!("cu{}", std::process::id()));
        if std::fs::write(&tmp, format!("{}\n", kept.join("\n"))).is_ok()
            && std::fs::rename(&tmp, &path).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn evaluate(tab: &Tab, js: &str) -> Option<String> {
    let params = format!(
        "{{\"expression\":{},\"returnByValue\":true}}",
        crate::server::json_string(js)
    );
    let reply = crate::server::tab_command(tab, "Runtime.evaluate", &params).ok()?;
    crate::server::json_string_value(&reply, "result.result.value")
}

/// Bring `tab` back if a governor parked it. Cheap when nothing is parked:
/// one failed `stat` (or none, for a browser cu did not launch).
pub fn wake(tab: &Tab) {
    let Some(target) = tab.target.as_deref() else {
        return;
    };
    let Some((entry, sx, sy)) = parked_line(target) else {
        return;
    };
    if entry < 0 {
        return;
    }
    // Idempotent: a tab that is no longer blank already came back (another
    // command got here first, or the governor has not rewritten its list yet).
    // Navigating again would reload the page and lose what was typed into it.
    if evaluate(tab, "location.href").is_some_and(|href| href != "about:blank") {
        forget(target);
        return;
    }
    let params = format!("{{\"entryId\":{entry}}}");
    if crate::server::tab_command(tab, "Page.navigateToHistoryEntry", &params).is_err() {
        // The browser no longer knows that entry: let the page stay blank and
        // leave the line for the governor to clean up.
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if evaluate(tab, "document.readyState === 'complete'").as_deref() == Some("true") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if sx != 0 || sy != 0 {
        let _ = evaluate(tab, &format!("window.scrollTo({sx},{sy});1"));
    }
    forget(target);
    eprintln!("cu: tab {target} restored from hibernation");
}

/// The parked URLs, for `cu tabs` and diagnostics: `(target, url, title)`.
pub fn parked() -> Vec<(String, String, String)> {
    let Some(path) = marker() else {
        return Vec::new();
    };
    let Ok(body) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    body.lines()
        .filter_map(|line| {
            let (target, rest) = line.split_once(' ')?;
            let mut fields = rest.splitn(4, ' ');
            let _entry = fields.next()?;
            let _x = fields.next()?;
            let _y = fields.next()?;
            let tail = fields.next().unwrap_or("");
            let (url, title) = tail.split_once('\t').unwrap_or((tail, ""));
            Some((target.to_string(), url.to_string(), title.to_string()))
        })
        .collect()
}
