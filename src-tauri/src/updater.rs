//! App updates from GitHub Releases (`latest.json`, written by the release workflow), installed
//! through `tauri-plugin-updater`, which checks each package against the public key in
//! `tauri.conf.json` before installing it.
//!
//! Consent: this is the second network path in the app (after pack downloads). A check runs
//! only when the user presses "Check for updates" in Settings, or once a day if they turned on
//! "Check for updates automatically" (off by default). An update is installed only from their
//! button. A check sends nothing but an ordinary HTTPS request for one file.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::settings::{self, Settings};

/// Emitted while an update downloads (`UpdateProgress`).
const PROGRESS_EVENT: &str = "update-progress";
/// Emitted when an automatic check found an update (payload: `UpdateInfo`).
const AVAILABLE_EVENT: &str = "update-available";

const DAY: u64 = 24 * 60 * 60;

#[derive(Default)]
pub struct Updates {
    /// The newest update a check found, kept so "Install" doesn't need a second check.
    found: Mutex<Option<Update>>,
    installing: AtomicBool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub current: String,
    /// Release notes, if the release has any.
    pub notes: Option<String>,
    /// Publish date (RFC 3339), if known.
    pub date: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct UpdateProgress {
    done: u64,
    total: Option<u64>,
}

fn info(update: &Update) -> UpdateInfo {
    UpdateInfo {
        version: update.version.clone(),
        current: update.current_version.clone(),
        notes: update.body.clone().filter(|b| !b.trim().is_empty()),
        date: update.raw_json.get("pub_date").and_then(|d| d.as_str()).map(str::to_string),
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Asks GitHub for the latest release. Only call this with the user's consent (see the module docs).
async fn check(app: &AppHandle) -> Result<Option<UpdateInfo>, String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    let found = updater.check().await.map_err(|e| {
        crate::log!("update check failed: {e}");
        format!("Could not check for updates: {e}")
    })?;
    let mut current = settings::load(app);
    current.last_update_check = Some(now());
    let _ = settings::save(app, &current);
    let info = found.as_ref().map(info);
    match &info {
        Some(i) => crate::log!("update available: {} (running {})", i.version, i.current),
        None => crate::log!("no update available"),
    }
    *app.state::<Updates>().found.lock().unwrap() = found;
    Ok(info)
}

/// Settings → "Check for updates" (the user pressed it).
#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    check(&app).await
}

/// The update an earlier check found, if any (no network).
#[tauri::command]
pub fn pending_update(state: State<Updates>) -> Option<UpdateInfo> {
    state.found.lock().unwrap().as_ref().map(info)
}

/// Settings → "Download and install" (the user pressed it). Restarts the app when done; on
/// Windows the installer closes the app itself and starts the new version.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    let state = app.state::<Updates>();
    let update = state.found.lock().unwrap().clone().ok_or("No update to install. Check for updates first.")?;
    if state.installing.swap(true, Ordering::SeqCst) {
        return Err("An update is already being installed.".into());
    }
    crate::log!("installing update {}", update.version);
    let mut done = 0u64;
    let mut last = Instant::now() - Duration::from_secs(1);
    let emitter = app.clone();
    let result = update
        .download_and_install(
            |chunk, total| {
                done += chunk as u64;
                if last.elapsed() >= Duration::from_millis(120) || total == Some(done) {
                    last = Instant::now();
                    let _ = emitter.emit(PROGRESS_EVENT, UpdateProgress { done, total });
                }
            },
            || {},
        )
        .await;
    app.state::<Updates>().installing.store(false, Ordering::SeqCst);
    if let Err(e) = result {
        crate::log!("update failed: {e}");
        return Err(format!("The update could not be installed: {e}"));
    }
    crate::log!("update {} installed; restarting", update.version);
    app.restart();
}

/// Settings → "Check for updates automatically".
#[tauri::command]
pub fn set_update_check(app: AppHandle, enabled: bool) -> Result<Settings, String> {
    let mut current = settings::load(&app);
    current.auto_update = enabled;
    settings::save(&app, &current)?;
    Ok(current)
}

/// Whether an automatic check is due: the user opted in and the last one was a day ago or more.
fn due(settings: &Settings, now: u64) -> bool {
    settings.auto_update && settings.last_update_check.is_none_or(|t| now.saturating_sub(t) >= DAY)
}

/// Background loop for opted-in automatic checks: a minute after start, then hourly it sees
/// whether a day has passed since the last check. Reads the setting each time, so turning it
/// off in Settings takes effect without a restart.
pub fn start(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(60));
        loop {
            if due(&settings::load(&app), now()) {
                let known = pending_update(app.state::<Updates>()).map(|i| i.version);
                if let Ok(Some(found)) = tauri::async_runtime::block_on(check(&app)) {
                    // Announce each new version once per session.
                    if known.as_deref() != Some(found.version.as_str()) {
                        let _ = app.emit(AVAILABLE_EVENT, &found);
                        crate::notify::update_available(&app, &found.version);
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(60 * 60));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(auto_update: bool, last: Option<u64>) -> Settings {
        Settings { auto_update, last_update_check: last, ..Settings::default() }
    }

    #[test]
    fn never_checks_without_consent() {
        assert!(!due(&with(false, None), 10 * DAY));
        assert!(!due(&with(false, Some(0)), 10 * DAY));
    }

    #[test]
    fn checks_once_a_day_when_opted_in() {
        assert!(due(&with(true, None), 5));
        assert!(!due(&with(true, Some(100)), 100 + DAY - 1));
        assert!(due(&with(true, Some(100)), 100 + DAY));
        // A clock that went backwards doesn't trigger a check storm.
        assert!(!due(&with(true, Some(100)), 50));
    }
}
