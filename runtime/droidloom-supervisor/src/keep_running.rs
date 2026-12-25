//! The apps whose task keeps running while their window is hidden, kept on
//! the host for the presenter (`droidloom_contracts::keep_running`).

use std::fs;
use std::path::Path;

use droidloom_contracts::keep_running::{self, KeepRunning};

use super::{ControlError, io_error, user_file};

/// What host user `uid` keeps running; nothing when the file is missing.
pub(super) fn read(uid: u32) -> KeepRunning {
    read_at(&keep_running::path(uid))
}

/// Turns the setting on or off for `package` of host user `uid`.
pub(super) fn set(uid: u32, package: &str, on: bool) -> Result<(), ControlError> {
    set_at(&keep_running::path(uid), package, on)
}

fn read_at(path: &Path) -> KeepRunning {
    fs::read(path)
        .map(|bytes| KeepRunning::parse(&bytes))
        .unwrap_or_default()
}

fn set_at(path: &Path, package: &str, on: bool) -> Result<(), ControlError> {
    let mut keep = read_at(path);
    if !keep.set(package, on) {
        return Ok(());
    }
    user_file::replace(path, &keep.to_bytes())
        .map_err(|error| io_error("writing the keep-running file", error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_land_in_the_file_and_leave_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("1000").join("keep-running-v1.json");
        assert!(!read_at(&path).keeps("com.example.game"));
        set_at(&path, "com.example.game", true).unwrap();
        set_at(&path, "com.example.other", true).unwrap();
        assert!(read_at(&path).keeps("com.example.game"));
        set_at(&path, "com.example.game", false).unwrap();
        let keep = read_at(&path);
        assert!(!keep.keeps("com.example.game"));
        assert!(keep.keeps("com.example.other"));
        assert!(!path.with_extension("json.tmp").exists());
    }
}
