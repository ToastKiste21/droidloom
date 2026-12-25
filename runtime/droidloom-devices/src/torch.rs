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
use std::sync::{Mutex, PoisonError};

use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{MAX_RECORD, Message};
use zbus::zvariant::OwnedObjectPath;

use crate::Bus;

const LEDS: &str = "/sys/class/leds";
const LOGIND: &str = "org.freedesktop.login1";

/// The LEDs an app lit through this broker, for [`put_out`].
static LIT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

struct Led {
    name: String,
    folder: PathBuf,
    max: u32,
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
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
            is_flash(&name, &folder).then_some(Led { name, folder, max })
        })
        .collect();
    leds.sort_by(|left, right| left.name.cmp(&right.name));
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

fn write(led: &Led, raw: u32, bus: &Bus) -> Result<(), String> {
    let path = led.folder.join("brightness");
    // Written, not created: a device that is gone stays gone.
    let direct = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|mut file| io::Write::write_all(&mut file, raw.to_string().as_bytes()));
    match direct {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
        Err(error) => return Err(format!("{}: {error}", led.name)),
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
            &("leds", led.name.as_str(), raw),
        )
        .map(|_| ())
    })
    .map_err(|error| format!("logind SetBrightness on {} failed: {error}", led.name))
}

/// Lights every LED at `level` of the brightest one's `max`, or puts them out.
fn set(leds: &[Led], level: u32, bus: &Bus) -> bool {
    let (max, _) = light(leds);
    if max == 0 {
        return false;
    }
    let mut done = false;
    for led in leds {
        let raw = if level == 0 {
            0
        } else {
            scaled(level.min(max), max, led.max)
        };
        // Noted before it burns.
        let mut lit = LIT.lock().unwrap_or_else(PoisonError::into_inner);
        lit.retain(|folder| *folder != led.folder);
        if raw != 0 {
            lit.push(led.folder.clone());
        }
        drop(lit);
        match write(led, raw, bus) {
            Ok(()) => done = true,
            Err(error) => eprintln!("droidloom-devices: flash light: {error}"),
        }
    }
    done
}

/// Puts out what Android left burning; for a broker that is stopping.
pub fn put_out() {
    for folder in LIT.lock().unwrap_or_else(PoisonError::into_inner).drain(..) {
        let _ = fs::write(folder.join("brightness"), "0");
    }
}

/// Puts the light out when the connection that lit it ends.
struct Burning<'a> {
    leds: Vec<Led>,
    bus: &'a Bus,
    lit: bool,
}

impl Drop for Burning<'_> {
    fn drop(&mut self) {
        if self.lit {
            set(&self.leds, 0, self.bus);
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
                let done = set(&burning.leds, level, bus);
                burning.lit = done && level != 0;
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
        let names: Vec<String> = find(&root).into_iter().map(|led| led.name).collect();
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
        assert!(set(&burning.leds, 4, &bus));
        burning.lit = true;
        assert_eq!(level(&root, "white:flash"), 4);
        // More than it can: the kernel's limit.
        assert!(set(&burning.leds, 99, &bus));
        assert_eq!(level(&root, "white:flash"), 7);
        drop(burning);
        assert_eq!(level(&root, "white:flash"), 0);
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
