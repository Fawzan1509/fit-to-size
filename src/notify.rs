use notify_rust::Notification;
use winreg::{enums::HKEY_CURRENT_USER, RegKey};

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

/// Fire-and-forget toast; failures are ignored (a notification must never crash the tool).
pub fn show(title: &str, body: &str) {
    let mut n = Notification::new();
    n.summary(title).body(body);
    if let Some(app_id) = active_app_id() {
        n.app_id(app_id);
    }
    let _ = n.show();
}
