//! Updates from GitHub, only when asked for in Settings or the tray. The latest release
//! holds one small file per system saying which version it is and where its signed
//! download is (tools/update_manifest.py writes it).

use crate::queue::Queue;
use crate::logfile;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Error, Update, UpdaterExt};

/// How long GitHub gets to answer whether there's a new version.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const QUEUE_POLL: Duration = Duration::from_millis(500);

/// The update found by the last check, and whether it's being installed.
#[derive(Default)]
pub struct Updates {
    found: Mutex<Option<Update>>,
    installing: Mutex<bool>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Found {
    pub version: String,
    pub notes: String,
}

/// What an install is doing, sent to the Settings window as `update:progress`.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "step", rename_all = "snake_case")]
enum Step {
    Downloading { percent: Option<u32> },
    /// Installing closes Corolla, so files still converting finish first.
    Waiting,
    Installing,
}

/// The reason in words for the Settings window; the log gets the details.
fn explain(error: &Error) -> &'static str {
    match error {
        Error::Reqwest(_) | Error::Network(_) => "Couldn't reach GitHub. Check your connection and try again.",
        // No file for this system in the latest release, or GitHub answered with an error.
        Error::ReleaseNotFound => "GitHub has no update information for this system right now. Try again later.",
        Error::Minisign(_)
        | Error::Base64(_)
        | Error::SignatureUtf8(_)
        | Error::SignedVersionMismatch { .. }
        | Error::MissingSignedVersion => {
            "The download isn't signed by Corolla's author, so it wasn't installed."
        }
        _ => "The update didn't work. Details are in the log (tray menu, Open log folder).",
    }
}

fn fail(what: &str, error: &Error) -> String {
    logfile::line(format!("{what}: {error}"));
    explain(error).to_string()
}

/// Settings window: this version, such as "0.5.0".
#[tauri::command]
pub fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

/// Settings window: asks GitHub for a newer version. None if there isn't one.
#[tauri::command]
pub async fn check_update(app: AppHandle, updates: State<'_, Updates>) -> Result<Option<Found>, String> {
    let updater = app
        .updater_builder()
        .timeout(CHECK_TIMEOUT)
        .build()
        .map_err(|e| fail("Can't check for updates", &e))?;
    let update = updater.check().await.map_err(|e| fail("Can't check for updates", &e))?;
    let found = update.as_ref().map(|u| Found {
        version: u.version.clone(),
        notes: u.body.clone().unwrap_or_default(),
    });
    *updates.found.lock().unwrap() = update;
    Ok(found)
}

/// Settings window: downloads the update found by the last check, checks its signature,
/// waits for running conversions, then installs it and starts the new version.
#[tauri::command]
pub async fn install_update(app: AppHandle, updates: State<'_, Updates>) -> Result<(), String> {
    let Some(mut update) = updates.found.lock().unwrap().clone() else {
        return Err("Check for updates first.".into());
    };
    if std::mem::replace(&mut *updates.installing.lock().unwrap(), true) {
        return Err("The update is already being installed.".into());
    }
    // The check's short limit would cut off a download of over 100 MB.
    update.timeout = None;
    let result = download_and_install(&app, &update).await;
    *updates.installing.lock().unwrap() = false;
    result.map_err(|e| fail(&format!("Can't update to {}", update.version), &e))
}

async fn download_and_install(app: &AppHandle, update: &Update) -> Result<(), Error> {
    let tell = |step: Step| {
        let _ = app.emit_to("settings", "update:progress", step);
    };
    logfile::line(format!("updating to {}", update.version));
    tell(Step::Downloading { percent: None });
    let (mut received, mut shown) = (0u64, None);
    let bytes = update
        .download(
            |chunk, total| {
                received += chunk as u64;
                let percent = percent_of(received, total);
                if percent != shown {
                    shown = percent;
                    tell(Step::Downloading { percent });
                }
            },
            || {},
        )
        .await?;
    let queue = app.state::<Arc<Queue>>().inner().clone();
    if queue.snapshot().is_some() {
        tell(Step::Waiting);
        while queue.snapshot().is_some() {
            pause(QUEUE_POLL).await;
        }
    }
    tell(Step::Installing);
    // On Windows this starts the installer and quits; the installer opens the new version.
    update.install(bytes)?;
    app.restart()
}

/// Waits without holding one of the async runtime's threads.
async fn pause(time: Duration) {
    let _ = tauri::async_runtime::spawn_blocking(move || std::thread::sleep(time)).await;
}

fn percent_of(received: u64, total: Option<u64>) -> Option<u32> {
    total.filter(|total| *total > 0).map(|total| (received * 100 / total).min(100) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_needs_a_known_size() {
        assert_eq!(percent_of(50, Some(200)), Some(25));
        assert_eq!(percent_of(300, Some(200)), Some(100), "never over 100");
        assert_eq!(percent_of(5, None), None);
        assert_eq!(percent_of(5, Some(0)), None);
    }

    #[test]
    fn a_bad_signature_is_told_apart_from_a_bad_connection() {
        assert!(explain(&Error::MissingSignedVersion).contains("isn't signed"));
        assert!(explain(&Error::Network("404".into())).contains("connection"));
        assert!(explain(&Error::ReleaseNotFound).contains("no update information"));
    }

    /// Updates only work from an https address, checked against a key, per system.
    #[test]
    fn updates_come_signed_from_the_latest_release() {
        let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let updater = &config["plugins"]["updater"];
        let endpoint = updater["endpoints"][0].as_str().unwrap();
        assert!(endpoint.starts_with("https://github.com/mttfntn/corolla-tool/releases/latest/download/"));
        assert!(endpoint.contains("{{target}}-{{arch}}"));
        assert!(updater["pubkey"].as_str().is_some_and(|key| !key.is_empty()));
        assert_eq!(updater["requireSignedVersion"], true);
    }
}
