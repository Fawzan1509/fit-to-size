use notify_rust::Notification;
use std::path::Path;
use winreg::{enums::HKEY_CURRENT_USER, RegKey};

use crate::{clipboard, log};

pub const APP_ID: &str = "FitToSize.App";

fn active_app_id() -> Option<&'static str> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = format!(r"Software\Classes\AppUserModelId\{APP_ID}");
    if hkcu.open_subkey(key).is_ok() {
        Some(APP_ID)
    } else {
        None
    }
}

fn build_notification(title: &str, body: &str) -> Notification {
    let mut n = Notification::new();
    n.summary(title).body(body);
    if let Some(app_id) = active_app_id() {
        n.app_id(app_id);
    }
    n
}

/// Fire-and-forget toast; failures are ignored (a notification must never crash the tool).
pub fn show(title: &str, body: &str) {
    let _ = build_notification(title, body).show();
}

/// Completion toast with "Copy file" and "Open folder" buttons.
pub fn show_done(title: &str, body: &str, output: &Path) {
    let mut n = build_notification(title, body);
    n.action("copy", "Copy file")
        .action("open_folder", "Open folder");

    let Ok(handle) = n.show() else {
        return;
    };

    if std::env::var_os("FIT_TO_SIZE_NO_TOAST_WAIT").is_some() {
        return;
    }

    handle.wait_for_action(|action| match action {
        "copy" => {
            if let Err(e) = clipboard::copy_file(output) {
                log::error(&format!("Clipboard copy failed: {e:#}"));
                show("Fit to Size: error", &format!("{e:#}"));
            }
        }
        "open_folder" => {
            if let Err(e) = clipboard::open_folder_and_select(output) {
                log::error(&format!("Open folder failed: {e:#}"));
            }
        }
        _ => {}
    });
}
