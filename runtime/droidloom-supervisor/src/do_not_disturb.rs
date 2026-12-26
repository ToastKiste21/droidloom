//! Android's "Do not disturb", which follows the host's: alarms ring and media
//! plays, everything else in Android is silent. Android keeps it across
//! restarts, and its modes of its own stay as they are.

use super::{ControlError, android_command};

/// `Settings.Global.ZEN_MODE_ALARMS`. Android's "total silence" would mute
/// alarms too, and a "priority" mode mutes them where its rules say so.
const ALARMS_ONLY: i32 = 3;
/// Android's global setting that says the host turned it on. It is kept beside
/// `zen_mode`, so a backup or other storage brings the two together.
const BY_HOST: &str = "droidloom_do_not_disturb";

/// Whether Android is as quiet as `set` makes it.
pub(super) fn read(pid: u32) -> Result<bool, ControlError> {
    level(pid).map(|level| level == ALARMS_ONLY)
}

/// Makes Android quiet, or takes that back, and says what came of it.
pub(super) fn set(pid: u32, enabled: bool) -> Result<&'static str, ControlError> {
    let before = level(pid)?;
    let by_host = android_command::setting(pid, "global", BY_HOST, 0)? == 1;
    // Noted before Android is quiet, forgotten once it no longer is.
    if enabled && !by_host {
        note(pid, "1")?;
    }
    let message = match command(enabled, by_host, before) {
        Some(wanted) => {
            let output = android_command::run(
                pid,
                10,
                &["/system/bin/cmd", "notification", "set_dnd", wanted],
            )?;
            check(enabled, &output, level(pid)?)?
        }
        None => check(enabled, "", before)?,
    };
    if !enabled && by_host {
        note(pid, "0")?;
    }
    Ok(message)
}

fn note(pid: u32, by_host: &str) -> Result<(), ControlError> {
    android_command::run(
        pid,
        10,
        &[
            "/system/bin/cmd",
            "settings",
            "put",
            "global",
            BY_HOST,
            by_host,
        ],
    )
    .map(drop)
}

/// What to tell Android at `level`. "off" ends the mode that is on by hand,
/// which is the person's own unless the host turned it on and it still has the
/// host's level.
fn command(enabled: bool, by_host: bool, level: i32) -> Option<&'static str> {
    match (enabled, by_host, level) {
        (true, _, _) => Some("alarms"),
        (false, true, ALARMS_ONLY) => Some("off"),
        (false, _, _) => None,
    }
}

fn level(pid: u32) -> Result<i32, ControlError> {
    android_command::setting(pid, "global", "zen_mode", 0)
}

fn check(enabled: bool, output: &str, level: i32) -> Result<&'static str, ControlError> {
    // The command ends with status zero whatever happens, but says so.
    let refused = output.to_ascii_lowercase().contains("error");
    match (enabled, level) {
        (true, ALARMS_ONLY) if !refused => Ok("Android is quiet except for alarms and media"),
        (false, 0) if !refused => Ok("Android's do not disturb is off"),
        // The person set up a mode in Android itself, and it is active now.
        (false, _) if !refused => Ok("Android stays quiet by a mode of its own"),
        _ => Err(ControlError::Invalid(format!(
            "Android did not turn do not disturb {} (zen_mode {level}): {}",
            if enabled { "on" } else { "off" },
            output.trim()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{check, command};

    #[test]
    fn quiet_means_alarms_only() {
        assert!(check(true, "", 3).is_ok());
        for level in [0, 1, 2] {
            assert!(check(true, "", level).is_err());
        }
    }

    #[test]
    fn only_what_the_host_turned_on_is_turned_off() {
        assert_eq!(command(false, true, 3), Some("off"));
        // The person's own "alarms only".
        assert_eq!(command(false, false, 3), None);
        for level in [0, 1, 2] {
            assert_eq!(command(false, true, level), None);
            assert_eq!(command(true, false, level), Some("alarms"));
        }
    }

    #[test]
    fn a_mode_of_androids_own_may_go_on() {
        assert!(check(false, "", 0).unwrap().contains("is off"));
        for level in [1, 2, 3] {
            assert!(check(false, "", level).unwrap().contains("of its own"));
        }
    }

    #[test]
    fn a_refusal_counts_although_the_command_succeeds() {
        let refusal = "Error occurred. Check logcat for details. Notification policy";
        assert!(check(false, refusal, 0).is_err());
        assert!(check(true, "error: permission denied: callingUid=2000\n", 3).is_err());
    }
}
