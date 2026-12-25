//! Android's list of installed apps, whose loss used to cost every app its data.
//!
//! Android deletes every app, and its data, that `packages.xml` does not name.
//! Two halves keep a damaged list from doing that:
//!
//! * The framework (`DroidloomAppKeeper` in `android/framework/0016`) reads the
//!   newest good copy, ends the boot when there is none and leaves [`LOST`] for
//!   the host. Apps a readable list does not name are moved below [`SET_ASIDE`].
//! * The host keeps copies of its own in [`KEPT`], outside Android's storage,
//!   once Android has read the list in a boot and again after a clean stop. It
//!   looks at the list before Android starts. When every copy is damaged, it
//!   gives Android the kept one as the last it tries; without one, Android does
//!   not start. The host never deletes or replaces a list Android might read.
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::authentication::{open_at, unlink_at};

const LOST: &str = "data/system/droidloom-app-list-lost";
const SET_ASIDE: &str = "data/droidloom-set-aside";
const APPS: &str = "data/app";
const SYSTEM: [&str; 2] = ["data", "system"];

/// The copies in `/data/system`, in the order Android tries them.
const LISTS: [&str; 5] = [
    "packages-backup.xml",
    "packages.xml",
    "packages.xml.reservecopy",
    "packages.xml.previous",
    LAST_RESORT,
];
/// The last copy Android tries, and one it knows to be older than its apps.
const LAST_RESORT: &str = "packages.xml.good";

const DAMAGED: &str = "Android's list of installed apps is damaged. Droidloom stopped before any app or its data was changed.";

/// Root's copies below the cell's data directory, newest first.
const KEPT: &str = "app-list";
const GENERATIONS: [&str; 2] = ["packages.xml", "packages.xml.older"];

/// The list of a phone with 80 apps takes 0.4 MB.
const MAX_LIST: u64 = 64 * 1024 * 1024;
/// Android's binary XML starts with this and ends with the end of the document.
const BINARY_XML: &[u8] = b"ABX\0";
const BINARY_XML_END: u8 = 0x11;
const TEXT_XML: &[u8] = b"<?xml";
const TEXT_XML_END: &[u8] = b"</packages>";

/// What the host can tell about a copy without knowing its format in full.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    Missing,
    /// Empty, or no XML at all: Android cannot read it.
    Damaged,
    /// Starts well but does not end: Android decides.
    Cut,
    Complete,
}

fn state(bytes: &[u8]) -> State {
    let (starts, ends) = if bytes.starts_with(BINARY_XML) {
        (
            bytes.len() > BINARY_XML.len(),
            bytes.last() == Some(&BINARY_XML_END),
        )
    } else {
        (
            bytes.starts_with(TEXT_XML),
            bytes.trim_ascii_end().ends_with(TEXT_XML_END),
        )
    };
    match (starts, ends) {
        (false, _) => State::Damaged,
        (true, false) => State::Cut,
        (true, true) => State::Complete,
    }
}

/// `/data/system`, opened without following a link: Android writes there.
fn system(data_dir: &Path) -> io::Result<OwnedFd> {
    let mut directory = OwnedFd::from(File::open(data_dir)?);
    for name in SYSTEM {
        directory = open_at(&directory, name, libc::O_RDONLY | libc::O_DIRECTORY)?;
    }
    Ok(directory)
}

/// A plain file's contents and when it was written.
fn read(file: &File) -> io::Result<(Vec<u8>, SystemTime)> {
    let before = file.metadata()?;
    if !before.is_file() || before.len() > MAX_LIST {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_LIST).read_to_end(&mut bytes)?;
    Ok((bytes, file.metadata()?.modified()?))
}

/// One of Android's copies; none when there is no such file.
fn read_list(system: &OwnedFd, name: &str) -> io::Result<Option<(Vec<u8>, SystemTime)>> {
    // Whatever Android put there instead of a file must not block the daemon.
    match open_at(system, name, libc::O_RDONLY | libc::O_NONBLOCK) {
        Ok(file) => read(&File::from(file)).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn list_state(system: &OwnedFd, name: &str) -> State {
    match read_list(system, name) {
        Ok(Some((bytes, _))) => state(&bytes),
        Ok(None) => State::Missing,
        // The disk could not give it back.
        Err(_) => State::Damaged,
    }
}

/// The host's complete copies, newest first.
fn kept(data_dir: &Path) -> Vec<Vec<u8>> {
    GENERATIONS
        .iter()
        .filter_map(|name| {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(data_dir.join(KEPT).join(name))
                .ok()?;
            let (bytes, _) = read(&file).ok()?;
            (state(&bytes) == State::Complete).then_some(bytes)
        })
        .collect()
}

/// Look at the list before Android starts, and give Android the host's copy
/// when it has no good one of its own. Android must be stopped.
///
/// # Errors
///
/// Says why Android must not start: it would find no list to read.
pub(super) fn check(data_dir: &Path) -> Result<(), String> {
    let system = match system(data_dir) {
        Ok(system) => system,
        // Android has never run on this storage.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("Android's system folder cannot be opened: {error}")),
    };
    let best = LISTS
        .iter()
        .map(|name| list_state(&system, name))
        .max()
        .unwrap_or(State::Missing);
    // Android found no copy it could read in its last start, whatever they
    // look like from here.
    let refused = lost(data_dir).is_some();
    if best == State::Complete && !refused {
        return Ok(());
    }
    let installed = fs::read_dir(data_dir.join(APPS)).is_ok_and(|mut apps| apps.next().is_some());
    if best == State::Missing && !refused && !installed {
        // A first start, or Android began anew: there is nothing to lose.
        return Ok(());
    }
    let copies = kept(data_dir);
    // A copy that is already there did not help: the next older one may.
    let tried = read_list(&system, LAST_RESORT)
        .ok()
        .flatten()
        .and_then(|(bytes, _)| copies.iter().position(|copy| *copy == bytes));
    if let Some(copy) = copies.get(tried.map_or(0, |tried| tried + 1)) {
        match offer(&system, copy) {
            Ok(()) => {
                eprintln!(
                    "droidloomd: Android's list of installed apps is damaged; Android gets the copy kept in {}",
                    data_dir.join(KEPT).display()
                );
                return Ok(());
            }
            Err(error) => eprintln!("droidloomd: put back Android's list of apps: {error}"),
        }
    }
    if best >= State::Cut && !refused {
        // Android can tell better, and stops by itself when it cannot read it.
        return Ok(());
    }
    Err(if refused {
        reason(data_dir)
    } else {
        format!(
            "{DAMAGED}\nTo put a backup back: sudo droidloomctl restore FILE. To start with empty storage and keep the old one beside it: droidloomctl reset-data."
        )
    })
}

/// Put a kept list where Android looks last. A damaged file there is renamed.
fn offer(system: &OwnedFd, list: &[u8]) -> io::Result<()> {
    const PARTIAL: &str = "packages.xml.good.host";
    let owner = File::from(system.try_clone()?).metadata()?;
    match unlink_at(system, PARTIAL, 0) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = File::from(open_at(
        system,
        PARTIAL,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )?);
    file.set_permissions(fs::Permissions::from_mode(0o660))?;
    std::os::unix::fs::fchown(&file, Some(owner.uid()), Some(owner.gid()))?;
    file.write_all(list)?;
    file.sync_all()?;
    match rename_at(system, LAST_RESORT, "packages.xml.good.damaged") {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    rename_at(system, PARTIAL, LAST_RESORT)?;
    File::from(system.try_clone()?).sync_all()
}

fn rename_at(directory: &OwnedFd, from: &str, to: &str) -> io::Result<()> {
    let name = |name| CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput));
    let (from, to, directory) = (name(from)?, name(to)?, directory.as_raw_fd());
    // SAFETY: a valid directory descriptor and NUL-terminated names.
    if unsafe { libc::renameat(directory, from.as_ptr(), directory, to.as_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Keep Android's current list for a start that finds it damaged. Android has
/// read or written it in this boot. An unfinished one is left alone, also while
/// Android is `running` and may be writing it.
pub(super) fn keep(data_dir: &Path, running: bool) -> io::Result<()> {
    let system = system(data_dir)?;
    // Android writes the list anew while the backup is there.
    if list_state(&system, LISTS[0]) != State::Missing {
        return Ok(());
    }
    let Some((list, written)) = read_list(&system, LISTS[1])? else {
        return Ok(());
    };
    if state(&list) != State::Complete {
        return Ok(());
    }
    if running {
        let settled = SystemTime::now()
            .duration_since(written)
            // A clock that was set back says nothing about the file.
            .map_or(true, |age| age >= Duration::from_secs(1));
        let again = read_list(&system, LISTS[1])?;
        if !settled || again.is_none_or(|(bytes, _)| bytes != list) {
            return Ok(());
        }
    }
    let folder = data_dir.join(KEPT);
    match fs::DirBuilder::new().mode(0o700).create(&folder) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let newest = folder.join(GENERATIONS[0]);
    let before = fs::read(&newest).ok();
    if before.as_ref() == Some(&list) {
        return Ok(());
    }
    let fresh = folder.join("packages.xml.new");
    let _ = fs::remove_file(&fresh);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&fresh)?;
    file.write_all(&list)?;
    file.sync_all()?;
    // Only a complete copy becomes the older one.
    if before.is_some_and(|bytes| state(&bytes) == State::Complete) {
        fs::rename(&newest, folder.join(GENERATIONS[1]))?;
    }
    fs::rename(&fresh, &newest)?;
    File::open(&folder)?.sync_all()
}

/// Forget what an earlier start reported: this one reads the list again.
pub(super) fn clear(data_dir: &Path) -> io::Result<()> {
    match fs::remove_file(data_dir.join(LOST)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn reason(data_dir: &Path) -> String {
    format!(
        "{DAMAGED}\nTo put a backup back: sudo droidloomctl restore FILE. To let Android read the list again: sudo rm -f {}, then droidloomctl start.",
        data_dir.join(LOST).display()
    )
}

/// Why Android stopped its boot, when its list of apps is lost.
pub(super) fn lost(data_dir: &Path) -> Option<String> {
    // Android writes below data_dir: only a plain file counts, and none of
    // its text is shown.
    fs::symlink_metadata(data_dir.join(LOST))
        .is_ok_and(|metadata| metadata.file_type().is_file())
        .then(|| reason(data_dir))
}

/// The folder with apps and data Android did not recognize, when there is one.
pub(super) fn set_aside(data_dir: &Path) -> Option<PathBuf> {
    let folder = data_dir.join(SET_ASIDE);
    fs::symlink_metadata(&folder)
        .is_ok_and(|metadata| metadata.is_dir())
        .then_some(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &[u8] = b"ABX\0\x10a list\x11";
    const OLDER: &[u8] = b"ABX\0\x10an older list\x11";
    const CUT: &[u8] = b"ABX\0\x10a li";

    struct Storage(tempfile::TempDir);

    impl Storage {
        /// Android's storage with these files in /data/system.
        fn new(lists: &[(&str, &[u8])]) -> Self {
            let storage = Self(tempfile::tempdir().unwrap());
            fs::create_dir_all(storage.path().join("data/system")).unwrap();
            fs::create_dir_all(storage.path().join("data/app/some.app")).unwrap();
            for (name, bytes) in lists {
                storage.write(name, bytes);
            }
            storage
        }
        fn path(&self) -> &Path {
            self.0.path()
        }
        fn write(&self, name: &str, bytes: &[u8]) {
            fs::write(self.path().join("data/system").join(name), bytes).unwrap();
        }
        fn list(&self, name: &str) -> Option<Vec<u8>> {
            fs::read(self.path().join("data/system").join(name)).ok()
        }
        fn kept(&self, name: &str) -> Option<Vec<u8>> {
            fs::read(self.path().join(KEPT).join(name)).ok()
        }
        fn keep(&self) {
            keep(self.path(), false).unwrap();
        }
        /// What one start does before Android runs.
        fn start(&self) -> Result<(), String> {
            check(self.path())?;
            clear(self.path()).unwrap();
            Ok(())
        }
        fn android_gives_up(&self) {
            self.write("droidloom-app-list-lost", b"text from Android");
        }
    }

    #[test]
    fn tells_damaged_lists_from_complete_ones() {
        assert_eq!(state(b""), State::Damaged);
        assert_eq!(state(&[0; 4096]), State::Damaged);
        assert_eq!(state(b"ABX\0"), State::Damaged);
        assert_eq!(state(GOOD), State::Complete);
        assert_eq!(state(CUT), State::Cut);
        // The end of the file was lost to zeros.
        assert_eq!(state(&[GOOD, &[0; 512]].concat()), State::Cut);
        assert_eq!(
            state(b"<?xml version='1.0'?>\n<packages>\n</packages>\n"),
            State::Complete
        );
        assert_eq!(state(b"<?xml version='1.0'?>\n<packages>\n"), State::Cut);
    }

    #[test]
    fn a_good_list_starts_and_nothing_is_touched() {
        let storage = Storage::new(&[("packages.xml", GOOD), ("packages.xml.reservecopy", b"")]);
        storage.keep();
        assert!(storage.start().is_ok());
        assert_eq!(storage.list(LAST_RESORT), None);
        assert_eq!(storage.kept("packages.xml").as_deref(), Some(GOOD));
        // One good copy of Android's own is enough.
        let storage = Storage::new(&[("packages.xml", b""), ("packages.xml.reservecopy", GOOD)]);
        assert!(storage.start().is_ok());
    }

    #[test]
    fn a_first_start_needs_no_list() {
        let empty = tempfile::tempdir().unwrap();
        assert!(check(empty.path()).is_ok());
        fs::create_dir_all(empty.path().join("data/system")).unwrap();
        fs::create_dir_all(empty.path().join("data/app")).unwrap();
        assert!(check(empty.path()).is_ok());
        // Installed apps without any list are not a first start.
        assert!(Storage::new(&[]).start().is_err());
        // Android emptied its storage: the old list has no say in the new one.
        let storage = Storage::new(&[("packages.xml", GOOD)]);
        storage.keep();
        fs::remove_dir_all(storage.path().join("data")).unwrap();
        assert!(storage.start().is_ok());
        fs::create_dir_all(storage.path().join("data/system")).unwrap();
        assert!(storage.start().is_ok());
        assert_eq!(storage.list(LAST_RESORT), None);
    }

    #[test]
    fn damaged_lists_never_start_android_blindly() {
        let lists = [
            ("packages.xml", &b""[..]),
            ("packages.xml.reservecopy", &[0; 64]),
        ];
        let storage = Storage::new(&lists);
        let reason = storage.start().unwrap_err();
        assert!(reason.starts_with(DAMAGED));
        // Asking again changes nothing, and every file is still there.
        assert!(storage.start().is_err());
        for (name, bytes) in lists {
            assert_eq!(storage.list(name).as_deref(), Some(bytes));
        }
    }

    #[test]
    fn the_hosts_copy_becomes_androids_last_resort() {
        let storage = Storage::new(&[("packages.xml", GOOD)]);
        storage.keep();
        storage.write("packages.xml", b"");
        storage.write(LAST_RESORT, &[0; 16]);
        assert!(storage.start().is_ok());
        assert_eq!(storage.list(LAST_RESORT).as_deref(), Some(GOOD));
        // The damaged files stay for whoever wants to look at them.
        assert_eq!(storage.list("packages.xml").as_deref(), Some(&b""[..]));
        assert_eq!(
            storage.list("packages.xml.good.damaged").as_deref(),
            Some(&[0; 16][..])
        );
        // From now on that copy counts as Android's own.
        assert!(storage.start().is_ok());
    }

    #[test]
    fn each_kept_copy_is_offered_once() {
        let storage = Storage::new(&[("packages.xml", OLDER)]);
        storage.keep();
        storage.write("packages.xml", GOOD);
        storage.keep();
        assert_eq!(storage.kept("packages.xml").as_deref(), Some(GOOD));
        assert_eq!(storage.kept("packages.xml.older").as_deref(), Some(OLDER));
        // Android cannot read what looks complete from here.
        storage.android_gives_up();
        assert!(storage.start().is_ok());
        assert_eq!(storage.list(LAST_RESORT).as_deref(), Some(GOOD));
        assert!(lost(storage.path()).is_none());
        storage.android_gives_up();
        assert!(storage.start().is_ok());
        assert_eq!(storage.list(LAST_RESORT).as_deref(), Some(OLDER));
        storage.android_gives_up();
        for _ in 0..3 {
            let reason = storage.start().unwrap_err();
            assert!(!reason.contains("text from Android"));
        }
        // Somebody asks to have the list read once more.
        clear(storage.path()).unwrap();
        assert!(storage.start().is_ok());
    }

    #[test]
    fn a_list_that_only_looks_cut_is_androids_decision() {
        let storage = Storage::new(&[("packages.xml", CUT)]);
        assert!(storage.start().is_ok());
        storage.android_gives_up();
        assert!(storage.start().is_err());
    }

    #[test]
    fn only_settled_complete_lists_are_kept() {
        let storage = Storage::new(&[("packages.xml", GOOD)]);
        storage.keep();
        for (backup, list) in [(None, CUT), (None, &b""[..]), (Some(GOOD), OLDER)] {
            if let Some(backup) = backup {
                storage.write("packages-backup.xml", backup);
            }
            storage.write("packages.xml", list);
            storage.keep();
            assert_eq!(storage.kept("packages.xml").as_deref(), Some(GOOD));
        }
        fs::remove_file(storage.path().join("data/system/packages-backup.xml")).unwrap();
        // Android may still be writing what it changed a moment ago.
        keep(storage.path(), true).unwrap();
        assert_eq!(storage.kept("packages.xml").as_deref(), Some(GOOD));
        storage.keep();
        assert_eq!(storage.kept("packages.xml").as_deref(), Some(OLDER));
        let mode = |path| fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(storage.path().join(KEPT)), 0o700);
        assert_eq!(mode(storage.path().join(KEPT).join("packages.xml")), 0o600);
    }

    #[test]
    fn links_and_pipes_from_android_are_not_followed() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("list"), GOOD).unwrap();
        let storage = Storage::new(&[]);
        let system = storage.path().join("data/system");
        std::os::unix::fs::symlink(outside.path().join("list"), system.join("packages.xml"))
            .unwrap();
        let pipe = CString::new(system.join(LAST_RESORT).to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert!(storage.start().is_err());
        assert!(keep(storage.path(), false).is_err());
        assert_eq!(storage.kept("packages.xml"), None);
        fs::remove_dir_all(&system).unwrap();
        std::os::unix::fs::symlink(outside.path(), &system).unwrap();
        assert!(storage.start().is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_lost_list_is_reported_until_the_next_start() {
        let data = tempfile::tempdir().unwrap();
        assert!(lost(data.path()).is_none());
        clear(data.path()).unwrap();
        fs::create_dir_all(data.path().join("data/system")).unwrap();
        fs::write(data.path().join(LOST), "text from Android").unwrap();
        let reason = lost(data.path()).unwrap();
        assert!(!reason.contains("text from Android"));
        clear(data.path()).unwrap();
        assert!(lost(data.path()).is_none());
    }

    #[test]
    fn only_a_plain_file_and_a_real_folder_count() {
        let data = tempfile::tempdir().unwrap();
        fs::create_dir_all(data.path().join("data/system")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", data.path().join(LOST)).unwrap();
        assert!(lost(data.path()).is_none());
        std::os::unix::fs::symlink("/etc", data.path().join(SET_ASIDE)).unwrap();
        assert!(set_aside(data.path()).is_none());
        fs::remove_file(data.path().join(SET_ASIDE)).unwrap();
        fs::create_dir(data.path().join(SET_ASIDE)).unwrap();
        assert_eq!(set_aside(data.path()), Some(data.path().join(SET_ASIDE)));
    }
}
