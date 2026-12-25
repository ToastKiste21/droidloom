//! A running cell's own directory on the host, below `/run`.
//!
//! Nothing may stay in it once Android has stopped: a start insists on a fresh
//! one. So everything Droidloom puts there is an [`Entry`], named once, in the
//! list below. Writers get their path from [`RuntimeDir::entry`], and
//! [`RuntimeDir::remove`] goes through the same list. The type has no `join`:
//! a new file has to be added here, and is removed from then on.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How an entry is removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    File,
    /// Goes with all that is in it: Droidloom's files, and what Android adds
    /// to the network controls it gets from there.
    Folder,
    /// Empty on the host, whose mounts are in the cell's namespace alone. It is
    /// never emptied: a mount that is still there leads to Android's data and
    /// the user's folders.
    MountPoint,
}

macro_rules! entries {
    ($($(#[$doc:meta])* $entry:ident: $kind:ident = $name:literal,)*) => {
        /// What Droidloom puts into a cell's runtime directory.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(crate) enum Entry {
            $($(#[$doc])* $entry,)*
        }

        impl Entry {
            const ALL: &[Self] = &[$(Self::$entry,)*];

            const fn definition(self) -> (&'static str, Kind) {
                match self {
                    $(Self::$entry => ($name, Kind::$kind),)*
                }
            }
        }
    };
}

entries! {
    /// Android's root directory.
    Root: MountPoint = "root",
    /// The system image below Android's root.
    SystemLower: MountPoint = "system-lower",
    /// Android's kernel command line.
    Cmdline: File = "android-cmdline",
    /// Android's boot configuration, over the one of a host that has its own.
    Bootconfig: File = "android-bootconfig",
    /// Product properties with the host's identity.
    ProductProperties: File = "android-product.prop",
    /// The service manager's service, as root.
    Servicemanager: File = "android-servicemanager.rc",
    /// The features of the devices this host has.
    HostDevices: File = "host-devices.xml",
    /// Android's NFC features.
    Nfc: File = "nfc.xml",
    /// The host's IPv4 forwarding before the cell. The network puts it back, so
    /// it ends before this directory goes.
    Ipv4Forward: File = "host-ipv4-forward.before",
    /// The owner's ADB key, and the files that let it in.
    Adb: Folder = "adb",
    /// The partitions' properties without the development image's.
    AppProperties: Folder = "android-properties",
    /// Control groups, task profiles and the services' CPU roles.
    CgroupPolicy: Folder = "cgroup-policy",
    /// Kernel controls Android may write without changing the host's.
    PrivateSysctls: Folder = "android-private-sysctls",
}

/// The path of a cell's runtime directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RuntimeDir(PathBuf);

impl From<PathBuf> for RuntimeDir {
    fn from(path: PathBuf) -> Self {
        Self(path)
    }
}

impl From<&str> for RuntimeDir {
    fn from(path: &str) -> Self {
        Self(path.into())
    }
}

impl RuntimeDir {
    /// The directory itself, to check or name it.
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn entry(&self, entry: Entry) -> PathBuf {
        self.0.join(entry.definition().0)
    }

    /// The `KeyMint` relay's socket. It is there before the cell starts, so it
    /// lies beside the directory, which must be new then.
    pub(crate) fn keymint_socket(&self) -> PathBuf {
        self.0.with_extension("keymint.sock")
    }

    /// Remove the directory with every [`Entry`] in it, and the `KeyMint`
    /// relay's socket. Whatever cannot be removed does not keep the rest.
    ///
    /// # Errors
    ///
    /// Names the first entry that stayed, or what is there beside the list.
    pub(crate) fn remove(&self) -> io::Result<()> {
        let entries = Entry::ALL.iter().map(|entry| {
            let kind = entry.definition().1;
            (self.entry(*entry), kind)
        });
        let mut failure = None;
        for (path, kind) in entries.chain([(self.keymint_socket(), Kind::File)]) {
            let removed = match kind {
                Kind::File => fs::remove_file(&path),
                Kind::Folder => fs::remove_dir_all(&path),
                Kind::MountPoint => fs::remove_dir(&path),
            };
            if let Err(error) = removed
                && error.kind() != io::ErrorKind::NotFound
            {
                failure.get_or_insert_with(|| named(&path, &error));
            }
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        match fs::remove_dir(&self.0) {
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                let rest: Vec<_> = fs::read_dir(&self.0)?
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect();
                Err(io::Error::new(
                    error.kind(),
                    format!("{error}: {} in {}", rest.join(", "), self.0.display()),
                ))
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(named(&self.0, &error)),
            _ => Ok(()),
        }
    }
}

fn named(path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory with all a cell can have in it.
    fn full(parent: &Path) -> RuntimeDir {
        let directory = RuntimeDir::from(parent.join("u1000"));
        fs::create_dir(directory.as_path()).unwrap();
        for entry in Entry::ALL {
            let path = directory.entry(*entry);
            match entry.definition().1 {
                Kind::File => fs::write(path, "x").unwrap(),
                Kind::MountPoint => fs::create_dir(path).unwrap(),
                Kind::Folder => {
                    fs::create_dir_all(path.join("net-core")).unwrap();
                    fs::write(path.join("generated"), "x").unwrap();
                    fs::write(path.join("net-core/from-android"), "x").unwrap();
                }
            }
        }
        fs::write(directory.keymint_socket(), "").unwrap();
        directory
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn all_that_is_listed_goes_with_the_directory() {
        let parent = tempfile::tempdir().unwrap();
        let directory = full(parent.path());
        // Also what lies beside it, and it may be gone already.
        for _ in 0..2 {
            directory.remove().unwrap();
            assert_eq!(names(parent.path()), [""; 0]);
        }
    }

    #[test]
    fn a_file_outside_the_list_stays_alone_and_is_named() {
        let parent = tempfile::tempdir().unwrap();
        let directory = full(parent.path());
        fs::write(directory.as_path().join("forgotten.xml"), "x").unwrap();
        let error = directory.remove().unwrap_err().to_string();
        assert!(error.contains("forgotten.xml"), "{error}");
        assert_eq!(names(directory.as_path()), ["forgotten.xml"]);
    }

    #[test]
    fn a_mount_point_is_never_emptied() {
        let parent = tempfile::tempdir().unwrap();
        let directory = full(parent.path());
        let photo = directory.entry(Entry::Root).join("photo");
        fs::write(&photo, "x").unwrap();
        let error = directory.remove().unwrap_err().to_string();
        assert!(error.contains("/u1000/root"), "{error}");
        assert!(photo.exists());
        assert_eq!(names(directory.as_path()), ["root"]);
    }

    #[test]
    fn a_link_in_the_directory_is_removed_and_not_followed() {
        let parent = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("photo"), "x").unwrap();
        let directory = RuntimeDir::from(parent.path().join("u1000"));
        fs::create_dir(directory.as_path()).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), directory.entry(Entry::Adb)).unwrap();
        directory.remove().unwrap();
        assert_eq!(names(elsewhere.path()), ["photo"]);
    }
}
