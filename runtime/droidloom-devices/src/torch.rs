//! Android's flash light on the host's.
//!
//! The camera provider asks how bright the host's flash light goes and sets
//! its level. The broker writes the kernel's LEDs, which are the ones Denial's
//! flash light tile drives: straight into sysfs when the user may, otherwise
//! through logind's `SetBrightness`. Only steady light is offered, within the
//! LED's `max_brightness`; the strobe with its higher current is not.
//!
//! The light goes out when Android says so, when the connection that lit it
//! ends, and when the broker is stopped, so that no app and no crash leaves it
//! burning.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{MAX_RECORD, Message};
use zbus::zvariant::OwnedObjectPath;

use crate::Bus;

const LEDS: &str = "/sys/class/leds";
const LOGIND: &str = "org.freedesktop.login1";

/// The LEDs an app lit through this broker and that are not known to be out,
/// for [`put_out`].
static LIT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

struct Led {
    folder: PathBuf,
    max: u32,
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn lit() -> MutexGuard<'static, Vec<PathBuf>> {
    LIT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `name` is a flash light, as Denial decides it: an LED that can
/// strobe, or one named for its function. A colour LED is none.
fn is_flash(name: &str, folder: &Path) -> bool {
    if folder.join("multi_intensity").exists() {
        return false;
    }
    let function = name.rsplit(':').next().unwrap_or(name).to_ascii_lowercase();
    folder.join("flash_strobe").exists()
        || function.starts_with("flash")
        || function.starts_with("torch")
}

/// The host's flash lights.
fn find(root: &Path) -> Vec<Led> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut leds: Vec<Led> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let folder = entry.path();
            let name = entry.file_name().into_string().ok()?;
            let max = read_u32(&folder.join("max_brightness")).filter(|max| *max > 0)?;
            is_flash(&name, &folder).then_some(Led { folder, max })
        })
        .collect();
    leds.sort_by(|left, right| left.folder.cmp(&right.folder));
    leds
}

/// The level of an LED that goes to `max` for `level` of `of`; never off, and
/// never above what the kernel allows it.
fn scaled(level: u32, of: u32, max: u32) -> u32 {
    let raw = (u64::from(level) * u64::from(max)).div_ceil(u64::from(of.max(1)));
    u32::try_from(raw).unwrap_or(max).clamp(1, max)
}

/// The brightest level and the usual one: half, as Denial's tile lights it.
fn light(leds: &[Led]) -> (u32, u32) {
    let max = leds.iter().map(|led| led.max).max().unwrap_or(0);
    (max, max.div_ceil(2))
}

fn write(folder: &Path, raw: u32, bus: &Bus) -> Result<(), String> {
    let name = folder
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let path = folder.join("brightness");
    // Written, not created: a device that is gone stays gone.
    let direct = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut file| io::Write::write_all(&mut file, raw.to_string().as_bytes()));
    match direct {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
        Err(error) => return Err(format!("{name}: {error}")),
    }
    bus.call(|bus| {
        let user: OwnedObjectPath = bus
            .call_method(
                Some(LOGIND),
                "/org/freedesktop/login1/user/self",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.login1.User", "Display"),
            )?
            .body()
            .deserialize::<zbus::zvariant::OwnedValue>()
            .and_then(|value| {
                <(String, OwnedObjectPath)>::try_from(value).map_err(zbus::Error::from)
            })
            .map(|(_, path)| path)?;
        bus.call_method(
            Some(LOGIND),
            user.as_str(),
            Some("org.freedesktop.login1.Session"),
            "SetBrightness",
            &("leds", name, raw),
        )
        .map(|_| ())
    })
    .map_err(|error| format!("logind SetBrightness on {name} failed: {error}"))
}

/// Lights every LED at `level` of the brightest one's `max`, or puts them out.
/// Lit is done when one burns, out when none does.
fn set(leds: &[Led], level: u32, bus: &Bus) -> bool {
    let (max, _) = light(leds);
    if max == 0 {
        return false;
    }
    let mut written = 0;
    for led in leds {
        let raw = if level == 0 {
            0
        } else {
            scaled(level.min(max), max, led.max)
        };
        // Noted before it burns, forgotten once it is out.
        if raw != 0 {
            let mut lit = lit();
            if !lit.contains(&led.folder) {
                lit.push(led.folder.clone());
            }
        }
        match write(&led.folder, raw, bus) {
            Ok(()) => {
                written += 1;
                if raw == 0 {
                    lit().retain(|folder| *folder != led.folder);
                }
            }
            Err(error) => eprintln!("droidloom-devices: flash light: {error}"),
        }
    }
    if level == 0 {
        written == leds.len()
    } else {
        written > 0
    }
}

/// Puts out what Android left burning; for a broker that is stopping. The bus
/// connection is its own: another thread may be waiting on the shared one.
pub fn put_out() {
    let bus = Bus(Mutex::new(None));
    for folder in lit().drain(..) {
        if let Err(error) = write(&folder, 0, &bus) {
            eprintln!("droidloom-devices: flash light left on: {error}");
        }
    }
}

/// Puts the light out when the connection that lit it ends.
struct Burning<'a> {
    leds: Vec<Led>,
    bus: &'a Bus,
    /// It may burn: Android lit it, and it is not known to be out.
    lit: bool,
}

impl Burning<'_> {
    fn set(&mut self, level: u32) -> bool {
        let done = set(&self.leds, level, self.bus);
        // A light that failed may burn all the same: logind can answer late.
        self.lit = level != 0 || (self.lit && !done);
        done
    }
}

impl Drop for Burning<'_> {
    fn drop(&mut self) {
        if self.lit {
            self.set(0);
        }
    }
}

/// Serves the camera provider's flash light connection, which began with
/// `first`, until it closes.
pub fn serve(socket: &SeqPacket, first: Message, bus: &Bus) -> io::Result<()> {
    let mut burning = Burning {
        leds: find(Path::new(LEDS)),
        bus,
        lit: false,
    };
    let mut bytes = vec![0; MAX_RECORD];
    let mut message = first;
    loop {
        let reply = match message {
            Message::TorchQuery => {
                let (max, usual) = light(&burning.leds);
                Message::TorchLight { max, usual }
            }
            Message::TorchSet { level } => {
                let done = burning.set(level);
                Message::TorchDone { done }
            }
            _ => return Err(io::Error::other("record for another endpoint")),
        };
        socket
            .send_record(&reply.encode(), &[])
            .map_err(io::Error::other)?;
        message = loop {
            match socket.receive_record_into(&mut bytes) {
                Ok(record) => break Message::decode(record.bytes).map_err(io::Error::other)?,
                Err(IpcError::PeerClosed) => return Ok(()),
                Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io::Error::other(error)),
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that light an LED share [`LIT`].
    static ONE: Mutex<()> = Mutex::new(());

    fn led(root: &Path, name: &str, max: u32, files: &[&str]) {
        let folder = root.join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("max_brightness"), format!("{max}\n")).unwrap();
        fs::write(folder.join("brightness"), "0\n").unwrap();
        for file in files {
            fs::write(folder.join(file), "0\n").unwrap();
        }
    }

    fn root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("droidloom-torch-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root
    }

    fn level(root: &Path, name: &str) -> u32 {
        read_u32(&root.join(name).join("brightness")).unwrap()
    }

    #[test]
    fn only_flash_lights_are_found() {
        let root = root("find");
        led(&root, "white:flash", 7, &["flash_strobe"]);
        led(&root, "rgb:flash-ring", 255, &["multi_intensity"]);
        led(&root, "blue:hci0-power", 255, &[]);
        led(&root, "led:torch_0", 100, &[]);
        led(&root, "white:flash-dead", 0, &["flash_strobe"]);
        let names: Vec<String> = find(&root)
            .into_iter()
            .map(|led| led.folder.file_name().unwrap().to_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["led:torch_0", "white:flash"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn levels_stay_within_the_led() {
        assert_eq!(scaled(1, 7, 7), 1);
        assert_eq!(scaled(4, 7, 7), 4);
        assert_eq!(scaled(1, 255, 7), 1);
        assert_eq!(scaled(255, 255, 7), 7);
        assert_eq!(scaled(u32::MAX, 1, 7), 7);
        assert_eq!(light(&[]), (0, 0));
    }

    #[test]
    fn the_light_goes_out_with_its_connection() {
        let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let root = root("burn");
        led(&root, "white:flash", 7, &["flash_strobe"]);
        let bus = Bus(Mutex::new(None));
        let leds = find(&root);
        assert_eq!(light(&leds), (7, 4));
        let mut burning = Burning {
            leds,
            bus: &bus,
            lit: false,
        };
        assert!(burning.set(4));
        assert_eq!(level(&root, "white:flash"), 4);
        // More than it can: the kernel's limit.
        assert!(burning.set(99));
        assert_eq!(level(&root, "white:flash"), 7);
        drop(burning);
        assert_eq!(level(&root, "white:flash"), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_light_that_did_not_go_out_is_tried_again() {
        let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let root = root("again");
        led(&root, "white:flash", 7, &["flash_strobe"]);
        let bus = Bus(Mutex::new(None));
        let mut burning = Burning {
            leds: find(&root),
            bus: &bus,
            lit: false,
        };
        assert!(burning.set(4));
        // A folder in place of the file: no write gets through.
        let file = root.join("white:flash/brightness");
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert!(!burning.set(0));
        assert!(burning.lit);
        assert_eq!(lit().len(), 1);
        fs::remove_dir(&file).unwrap();
        fs::write(&file, "4").unwrap();
        drop(burning);
        assert_eq!(level(&root, "white:flash"), 0);
        assert!(lit().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_stopping_broker_puts_it_out() {
        let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let root = root("stop");
        led(&root, "white:flash", 7, &["flash_strobe"]);
        let bus = Bus(Mutex::new(None));
        assert!(set(&find(&root), 2, &bus));
        assert_eq!(level(&root, "white:flash"), 2);
        put_out();
        assert_eq!(level(&root, "white:flash"), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_host_without_one_says_so() {
        let bus = Bus(Mutex::new(None));
        assert!(!set(&[], 3, &bus));
    }
}
