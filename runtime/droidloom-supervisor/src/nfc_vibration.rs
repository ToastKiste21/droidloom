//! Whether the phone vibrates when a card comes to it, kept on the host for the
//! device broker (`droidloom_contracts::nfc_vibration`). Android has no part in
//! it and need not run.

use std::fs;
use std::path::Path;

use droidloom_contracts::nfc_vibration::{self, NfcVibration};

use super::{ControlError, io_error, user_file};

/// What host user `uid` wants; the phone vibrates until they say no.
pub(super) fn read(uid: u32) -> bool {
    read_at(&nfc_vibration::path(uid))
}

/// Turns it on or off for host user `uid`, from the next card on.
pub(super) fn set(uid: u32, enabled: bool) -> Result<(), ControlError> {
    set_at(&nfc_vibration::path(uid), enabled)
}

fn read_at(path: &Path) -> bool {
    fs::read(path)
        .map(|bytes| NfcVibration::parse(&bytes))
        .unwrap_or_default()
        .enabled
}

fn set_at(path: &Path, enabled: bool) -> Result<(), ControlError> {
    user_file::replace(path, &NfcVibration { enabled }.to_bytes())
        .map_err(|error| io_error("writing the NFC vibration file", error))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn the_switch_is_on_until_turned_off_and_keeps_its_place() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("1000").join("nfc-vibration-v1.json");
        assert!(read_at(&path));
        for enabled in [false, true, false, false] {
            set_at(&path, enabled).unwrap();
            assert_eq!(read_at(&path), enabled);
        }
        // The broker reads it as the user.
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path) & 0o044, 0o044);
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn a_place_that_cannot_be_written_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("1000"), "a file").unwrap();
        let path = root.path().join("1000").join("nfc-vibration-v1.json");
        assert!(set_at(&path, false).is_err());
        assert!(read_at(&path));
    }
}
