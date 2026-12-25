//! Whether Android briefly shows each character typed into a password field.
//! Android keeps the settings across restarts.

use super::{ControlError, android_command};

/// The settings behind it: table, key and Android's value while unset. Apps
/// built for Android 17 read one for the screen's keyboard and one for real
/// keys, older ones the first. The host has a single switch.
const SETTINGS: [(&str, &str, i32); 3] = [
    ("system", "show_password", 1),
    ("secure", "show_password_touch", 0),
    ("secure", "show_password_physical", 0),
];

/// Whether any app shows them: "off" must not hide that some still do.
pub(super) fn read(pid: u32) -> Result<bool, ControlError> {
    for (table, key, unset) in SETTINGS {
        if android_command::setting(pid, table, key, unset)? != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Shows or hides them in every app.
pub(super) fn set(pid: u32, enabled: bool) -> Result<(), ControlError> {
    let wanted = i32::from(enabled);
    let value = wanted.to_string();
    for (table, key, unset) in SETTINGS {
        let output = android_command::run(
            pid,
            10,
            &["/system/bin/cmd", "settings", "put", table, key, &value],
        )?;
        if android_command::setting(pid, table, key, unset)? != wanted {
            return Err(ControlError::Invalid(format!(
                "Android did not keep its setting {key}: {}",
                output.trim()
            )));
        }
    }
    Ok(())
}
