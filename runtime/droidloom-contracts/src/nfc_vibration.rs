//! Whether the phone vibrates when a card comes to it.
//!
//! Android says nothing when it finds a card that no app takes. The host's
//! device broker vibrates for every card instead, unless the user does not want
//! that. droidloomd, as root, writes one file per host user when the user
//! changes it; the broker, as that user, reads it when a card came.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::keep_running::ROOT;

/// The file's name in the user's folder.
pub const FILE_NAME: &str = "nfc-vibration-v1.json";

/// The file of host user `uid`.
#[must_use]
pub fn path(uid: u32) -> PathBuf {
    PathBuf::from(ROOT).join(uid.to_string()).join(FILE_NAME)
}

/// What the file holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NfcVibration {
    /// The phone vibrates.
    pub enabled: bool,
}

impl Default for NfcVibration {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl NfcVibration {
    /// Reads the file's bytes; it vibrates when they are not to be read.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Self {
        serde_json::from_slice(bytes).unwrap_or_default()
    }

    /// The file's bytes.
    #[must_use]
    pub fn to_bytes(self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(&self).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_round_trips() {
        for enabled in [false, true] {
            let kept = NfcVibration { enabled };
            assert_eq!(NfcVibration::parse(&kept.to_bytes()), kept);
        }
    }

    #[test]
    fn it_vibrates_until_the_user_says_no() {
        for bytes in [&b""[..], b"{", b"{}", b"{\"enabled\":0}"] {
            assert!(NfcVibration::parse(bytes).enabled);
        }
        assert!(!NfcVibration::parse(b"{\"enabled\":false}\n").enabled);
    }

    #[test]
    fn each_user_has_a_file() {
        assert_eq!(
            path(1000),
            PathBuf::from("/var/lib/droidloom/users/1000/nfc-vibration-v1.json")
        );
    }
}
