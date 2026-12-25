//! NFC in Android: whether it can use the host's controller, and its own switch
//! for it. Android keeps the switch across restarts, so the host keeps nothing.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{ControlError, android_command};
use crate::development::{ANDROID_NFC_CONTROLLER, NFC_CONTROLLER, NFC_FEATURES, NFC_SWITCH};

/// What NFC in Android does.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NfcState {
    /// The host has no controller and none is set up for Android.
    Absent,
    /// Android is off or still starting.
    AndroidOff,
    /// NFC is off.
    Off,
    /// NFC is on.
    On,
    /// NFC cannot be used.
    Error {
        /// Why not.
        reason: NfcProblem,
    },
}

/// Why NFC in Android cannot be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NfcProblem {
    /// It is set up, but the host's driver offers no controller.
    NoController,
    /// The host has a controller, but it is not set up for Android.
    NotSetUp,
    /// Android was already running when the controller was set up.
    RestartAndroid,
    /// Android's NFC service does not answer.
    NoAnswer,
}

impl NfcState {
    /// The state in words, for `ControlResponse::message`.
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::Absent => "this device has no NFC for Android",
            Self::AndroidOff => "Android is not ready",
            Self::Off => "NFC is off",
            Self::On => "NFC is on",
            Self::Error { reason } => match reason {
                NfcProblem::NoController => "the host's NFC driver offers no controller",
                NfcProblem::NotSetUp => "the NFC controller is not set up for Android",
                NfcProblem::RestartAndroid => "Android finds the NFC controller once it restarts",
                NfcProblem::NoAnswer => "Android's NFC service does not answer",
            },
        }
    }
}

/// NFC as it is now, with `init` Android's init once Android is ready.
pub(super) fn read(init: Option<u32>) -> NfcState {
    state(
        Path::new(NFC_SWITCH).exists(),
        Path::new(NFC_CONTROLLER).exists(),
        init,
        |init| has_controller(&PathBuf::from(format!("/proc/{init}/root"))),
        enabled,
    )
}

/// Turns NFC on or off. Android answers first and switches after.
pub(super) fn set(init: u32, on: bool) -> Result<(), ControlError> {
    android_command::run(init, 5, switch(on)).map(drop)
}

fn switch(on: bool) -> &'static [&'static str] {
    if on {
        &["/system/bin/cmd", "nfc", "enable-nfc"]
    } else {
        // Android wants the brackets. Without the word NFC is on again after a
        // restart; turning it on is always kept.
        &["/system/bin/cmd", "nfc", "disable-nfc", "[persist]"]
    }
}

fn state(
    set_up: bool,
    controller: bool,
    init: Option<u32>,
    has_controller: impl FnOnce(u32) -> bool,
    enabled: impl FnOnce(u32) -> Option<bool>,
) -> NfcState {
    let reason = match (set_up, controller, init) {
        (false, false, _) => return NfcState::Absent,
        (_, _, None) => return NfcState::AndroidOff,
        (true, false, _) => NfcProblem::NoController,
        (false, true, _) => NfcProblem::NotSetUp,
        (true, true, Some(init)) if !has_controller(init) => NfcProblem::RestartAndroid,
        (true, true, Some(init)) => match enabled(init) {
            Some(true) => return NfcState::On,
            Some(false) => return NfcState::Off,
            None => NfcProblem::NoAnswer,
        },
    };
    NfcState::Error { reason }
}

/// Whether the cell below `root` was started with the controller. Without the
/// feature Android runs no NFC, even if ueventd made the node later.
fn has_controller(root: &Path) -> bool {
    root.join(ANDROID_NFC_CONTROLLER).exists()
        && fs::read_to_string(root.join(NFC_FEATURES))
            .is_ok_and(|features| features.contains("\"android.hardware.nfc\""))
}

/// Android's own answer. Clients wait three seconds for theirs.
fn enabled(init: u32) -> Option<bool> {
    let output = android_command::run(init, 2, &["/system/bin/cmd", "nfc", "status"]).ok()?;
    parse_status(&output)
}

fn parse_status(output: &str) -> Option<bool> {
    output.lines().find_map(|line| match line.trim() {
        "Nfc is enabled" => Some(true),
        "Nfc is disabled" => Some(false),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unasked<T>(_: u32) -> T {
        panic!("Android must not be asked");
    }

    fn error(reason: NfcProblem) -> NfcState {
        NfcState::Error { reason }
    }

    #[test]
    fn a_device_without_nfc_has_none_with_or_without_android() {
        for init in [None, Some(1)] {
            assert_eq!(
                state(false, false, init, unasked, unasked),
                NfcState::Absent
            );
        }
    }

    #[test]
    fn android_is_asked_only_once_it_runs_with_the_controller() {
        for (set_up, controller) in [(true, true), (true, false), (false, true)] {
            assert_eq!(
                state(set_up, controller, None, unasked, unasked),
                NfcState::AndroidOff
            );
        }
        assert_eq!(
            state(true, false, Some(1), unasked, unasked),
            error(NfcProblem::NoController)
        );
        assert_eq!(
            state(false, true, Some(1), unasked, unasked),
            error(NfcProblem::NotSetUp)
        );
        assert_eq!(
            state(true, true, Some(1), |_| false, unasked),
            error(NfcProblem::RestartAndroid)
        );
        for (answer, expected) in [
            (Some(true), NfcState::On),
            (Some(false), NfcState::Off),
            (None, error(NfcProblem::NoAnswer)),
        ] {
            assert_eq!(state(true, true, Some(1), |_| true, |_| answer), expected);
        }
    }

    #[test]
    fn the_cell_has_nfc_with_the_node_and_the_feature() {
        let root = tempfile::tempdir().unwrap();
        let features = root.path().join(NFC_FEATURES);
        fs::create_dir_all(features.parent().unwrap()).unwrap();
        fs::create_dir(root.path().join("dev")).unwrap();
        fs::write(&features, "<permissions />\n").unwrap();
        fs::write(root.path().join(ANDROID_NFC_CONTROLLER), "").unwrap();
        assert!(!has_controller(root.path()));
        fs::write(&features, crate::development::nfc_features(false)).unwrap();
        assert!(has_controller(root.path()));
        fs::remove_file(root.path().join(ANDROID_NFC_CONTROLLER)).unwrap();
        assert!(!has_controller(root.path()));
    }

    #[test]
    fn only_androids_own_words_are_a_state() {
        assert_eq!(parse_status("Nfc is enabled\n"), Some(true));
        assert_eq!(
            parse_status("Nfc is disabled\n\nWARNING: linker: x\n"),
            Some(false)
        );
        assert_eq!(parse_status("cmd: Can't find service: nfc\n"), None);
        assert_eq!(parse_status(""), None);
    }

    #[test]
    fn off_is_kept_across_a_restart_of_android() {
        assert_eq!(switch(false).last(), Some(&"[persist]"));
        assert_eq!(switch(true).last(), Some(&"enable-nfc"));
    }

    #[test]
    fn states_read_as_clients_expect_them() {
        for (state, expected) in [
            (NfcState::Absent, r#"{"state":"absent"}"#),
            (NfcState::AndroidOff, r#"{"state":"android_off"}"#),
            (NfcState::Off, r#"{"state":"off"}"#),
            (NfcState::On, r#"{"state":"on"}"#),
            (
                error(NfcProblem::NoController),
                r#"{"state":"error","reason":"no_controller"}"#,
            ),
            (
                error(NfcProblem::NotSetUp),
                r#"{"state":"error","reason":"not_set_up"}"#,
            ),
            (
                error(NfcProblem::RestartAndroid),
                r#"{"state":"error","reason":"restart_android"}"#,
            ),
            (
                error(NfcProblem::NoAnswer),
                r#"{"state":"error","reason":"no_answer"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&state).unwrap(), expected);
            assert_eq!(serde_json::from_str::<NfcState>(expected).unwrap(), state);
        }
    }
}
