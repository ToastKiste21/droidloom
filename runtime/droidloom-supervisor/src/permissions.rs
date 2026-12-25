//! Android's own overview of its permissions: each with the apps that have it.

use super::{ControlError, android_command};

/// What Android's Settings starts for "Permission manager". Android would bring
/// a window the host hid back to the front unseen, so each request opens a new
/// one, and Android ends it once it is hidden.
const OPEN: &[&str] = &[
    "/system/bin/cmd",
    "activity",
    "start-activity",
    "--user",
    "0",
    // Freeform, as every window of Droidloom.
    "--windowingMode",
    "5",
    "--activity-multiple-task",
    "--activity-no-history",
    "-a",
    "android.intent.action.MANAGE_PERMISSIONS",
];

/// Opens the overview. The command fails when Android refuses, and does not
/// wait for the window.
pub(super) fn open(pid: u32) -> Result<(), ControlError> {
    android_command::run(pid, 10, OPEN).map(drop)
}
