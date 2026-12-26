//! Android's screen brightness on the host's backlight.
//!
//! Droidloom's SystemUI sends a level when an app changes Android's
//! brightness setting, and while an app's window asks for its own brightness,
//! as video players do. The broker writes the backlight the way the desktop
//! does: straight into sysfs when the user may, otherwise through logind's
//! `SetBrightness` on the user's display session. When no window asks any
//! more, the backlight goes back to the level before the first window's,
//! unless the user changed it meanwhile.
//!
//! The kernel wakes a poll on `actual_brightness` after every write, by
//! anyone. A change the broker did not write goes to Android once the level has
//! settled, so the apps see the level the host shows without following every
//! step of a fade. Without a backlight Android hears there is none
//! and its changes stay inside it.

use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{MAX_RECORD, Message};
use zbus::zvariant::OwnedObjectPath;

use crate::Bus;

const BACKLIGHTS: &str = "/sys/class/backlight";
const LOGIND: &str = "org.freedesktop.login1";
/// A fade writes a step every few milliseconds, and each one Android hears
/// wakes `system_server` and `SystemUI`. A level that stays this long is one.
const SETTLED: Duration = Duration::from_millis(300);

/// The backlight Denial drives too: a panel's own before a platform or
/// firmware one, then by name.
fn kind_priority(kind: &str) -> u8 {
    match kind {
        "raw" => 3,
        "platform" => 2,
        "firmware" => 1,
        _ => 0,
    }
}

struct Backlight {
    name: String,
    folder: PathBuf,
    max: u32,
}

impl Backlight {
    fn find(root: &Path) -> Option<Self> {
        let mut found: Vec<(u8, String, PathBuf, u32)> = fs::read_dir(root)
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let folder = entry.path();
                let max = read_u32(&folder.join("max_brightness"))?;
                let kind = fs::read_to_string(folder.join("type")).unwrap_or_default();
                let name = entry.file_name().into_string().ok()?;
                (max > 0).then(|| (kind_priority(kind.trim()), name, folder, max))
            })
            .collect();
        found.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        let (_, name, folder, max) = found.into_iter().next()?;
        Some(Self { name, folder, max })
    }

    /// The level asked for last, by anyone.
    fn raw(&self) -> Option<u32> {
        read_u32(&self.folder.join("brightness"))
    }

    fn raw_for(&self, level: f32) -> u32 {
        // A level is 0 to 1 and max a u32: the product fits.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let raw = (f64::from(level) * f64::from(self.max)).round() as u32;
        // Never off: a dark panel is not a brightness.
        raw.clamp(1, self.max)
    }

    fn level_of(&self, raw: u32) -> f32 {
        // Backlight codes are far below f32's exact integers in practice.
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        let level = (f64::from(raw) / f64::from(self.max)) as f32;
        level.clamp(0.0, 1.0)
    }

    fn write(&self, raw: u32, bus: &Bus) -> Result<(), String> {
        let direct = fs::write(self.folder.join("brightness"), raw.to_string());
        if direct.is_ok() {
            return Ok(());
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
                &("backlight", self.name.as_str(), raw),
            )
            .map(|_| ())
        })
        .map_err(|error| format!("logind SetBrightness on {} failed: {error}", self.name))
    }
}

fn read_u32(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// What the broker knows of the backlight while Android is connected.
#[derive(Debug, Default)]
struct Levels {
    /// The code the broker wrote last.
    written: Option<u32>,
    /// The code before the first window asked, while windows ask.
    before_window: Option<u32>,
    /// The code seen or written last.
    told: Option<u32>,
    /// The code Android's setting has: told by the broker or set by Android.
    setting: Option<u32>,
}

impl Levels {
    /// The backlight reads `raw`: whether anyone but Android changed it. Such
    /// a change is the user's, and stays.
    fn observed(&mut self, raw: u32) -> bool {
        if Some(raw) == self.written || Some(raw) == self.told {
            return false;
        }
        self.written = None;
        self.before_window = None;
        self.told = Some(raw);
        true
    }

    /// The code to write for Android's request, if the backlight should change.
    fn set(&mut self, current: u32, raw: u32, window: bool) -> Option<u32> {
        if window {
            self.before_window.get_or_insert(current);
        } else {
            self.before_window = None;
            self.setting = Some(raw);
        }
        self.wrote(current, raw)
    }

    /// The host's own level, not a window's, while Android's setting has
    /// another.
    fn unheard(&self) -> Option<u32> {
        self.before_window
            .or(self.told)
            .filter(|level| Some(*level) != self.setting)
    }

    /// The code to go back to when no window asks any more.
    fn release(&mut self, current: u32) -> Option<u32> {
        let before = self.before_window.take()?;
        // The user moved it meanwhile: theirs stays.
        if self.written.is_some_and(|written| written != current) {
            return None;
        }
        self.wrote(current, before)
    }

    fn wrote(&mut self, current: u32, raw: u32) -> Option<u32> {
        self.written = Some(raw);
        self.told = Some(raw);
        (raw != current).then_some(raw)
    }
}

fn send(socket: &SeqPacket, message: &Message) -> io::Result<()> {
    socket
        .send_record(&message.encode(), &[])
        .map_err(io::Error::other)
}

/// The level Android has yet to hear, until it has settled.
#[derive(Debug, Default)]
struct Pending(Option<(u32, Instant)>);

impl Pending {
    /// What Android has yet to hear now, if anything. Another level than before
    /// has to settle anew.
    fn update(&mut self, level: Option<u32>, due: Instant) {
        if self.0.map(|(raw, _)| raw) != level {
            self.0 = level.map(|raw| (raw, due));
        }
    }

    /// The level to tell now, if it is time.
    fn due(&mut self, now: Instant) -> Option<u32> {
        self.0.take_if(|(_, due)| *due <= now).map(|(raw, _)| raw)
    }

    /// What `poll` waits for at most; without a level, until something happens.
    fn timeout(&self, now: Instant) -> libc::c_int {
        self.0.map_or(-1, |(_, due)| {
            // Rounded up, or the last millisecond would spin.
            let wait = due
                .saturating_duration_since(now)
                .as_micros()
                .div_ceil(1000);
            libc::c_int::try_from(wait).unwrap_or(libc::c_int::MAX)
        })
    }
}

/// Polls `actual_brightness` until `stop` is readable, telling Android each
/// level it did not ask for.
fn watch(
    backlight: &Backlight,
    levels: &Mutex<Levels>,
    socket: &SeqPacket,
    stop: &OwnedFd,
) -> io::Result<()> {
    let actual = fs::File::open(backlight.folder.join("actual_brightness"))?;
    let rearm = || {
        // sysfs re-arms the poll on each read from the start.
        let mut bytes = [0u8; 16];
        // SAFETY: the buffer is writable for its length; the descriptor is open.
        unsafe {
            libc::pread(
                actual.as_raw_fd(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                0,
            )
        };
    };
    let wake = libc::pollfd {
        fd: actual.as_raw_fd(),
        events: libc::POLLPRI | libc::POLLERR,
        revents: 0,
    };
    follow(backlight, levels, socket, stop, wake, rearm)
}

/// The loop of [`watch`]: `wake` fires after a write, `rearm` readies it again.
fn follow(
    backlight: &Backlight,
    levels: &Mutex<Levels>,
    socket: &SeqPacket,
    stop: &OwnedFd,
    wake: libc::pollfd,
    rearm: impl Fn(),
) -> io::Result<()> {
    let mut pending = Pending::default();
    loop {
        rearm();
        let now = Instant::now();
        let due = {
            let mut levels = levels.lock().unwrap_or_else(PoisonError::into_inner);
            // Seen at once, told later: a window that lets go meanwhile must
            // not take the user's change back.
            if let Some(raw) = backlight.raw() {
                levels.observed(raw);
            }
            // Android starts from the host's level, without a wait. A setting
            // Android changed meanwhile replaces a level that settles; a
            // window's level does not.
            let first = levels.setting.is_none();
            pending.update(levels.unheard(), if first { now } else { now + SETTLED });
            let due = pending.due(now);
            if due.is_some() {
                levels.setting = due;
            }
            due
        };
        if let Some(raw) = due {
            send(
                socket,
                &Message::BrightnessState {
                    level: backlight.level_of(raw),
                },
            )?;
        }
        let mut fds = [
            wake,
            libc::pollfd {
                fd: stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: two valid pollfds; a change, the stop or a settled level wakes it.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, pending.timeout(Instant::now())) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if fds[1].revents != 0 {
            return Ok(());
        }
    }
}

/// Serves one Android connection.
pub fn serve(socket: &Arc<SeqPacket>, bus: &Bus) -> io::Result<()> {
    let Some(backlight) = Backlight::find(Path::new(BACKLIGHTS)).map(Arc::new) else {
        send(socket, &Message::BrightnessUnavailable)?;
        return drain(socket);
    };
    let levels = Arc::new(Mutex::new(Levels::default()));
    // SAFETY: eventfd takes no pointers; the result is checked.
    let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: eventfd returned a new descriptor that nothing else owns.
    let stop = Arc::new(unsafe { OwnedFd::from_raw_fd(raw) });
    let watcher = {
        let (backlight, levels, socket, stop) = (
            Arc::clone(&backlight),
            Arc::clone(&levels),
            Arc::clone(socket),
            Arc::clone(&stop),
        );
        std::thread::Builder::new()
            .name("brightness".into())
            .spawn(move || watch(&backlight, &levels, &socket, &stop))?
    };
    let served = requests(socket, &backlight, &levels, bus);
    // SystemUI went while a window held the backlight: the host gets its own back.
    let restore = backlight.raw().and_then(|current| {
        levels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .release(current)
    });
    if let Some(raw) = restore {
        if let Err(error) = backlight.write(raw, bus) {
            eprintln!("droidloom-devices: {error}");
        }
    }
    let one = 1u64.to_ne_bytes();
    // SAFETY: eight readable bytes to an open eventfd.
    unsafe { libc::write(stop.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    let watched = watcher
        .join()
        .map_err(|_| io::Error::other("brightness watcher panicked"))?;
    served.and(watched)
}

fn requests(
    socket: &SeqPacket,
    backlight: &Backlight,
    levels: &Mutex<Levels>,
    bus: &Bus,
) -> io::Result<()> {
    let mut bytes = vec![0; MAX_RECORD];
    loop {
        let record = match socket.receive_record_into(&mut bytes) {
            Ok(record) => record,
            Err(IpcError::PeerClosed) => return Ok(()),
            Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io::Error::other(error)),
        };
        let message = Message::decode(record.bytes).map_err(io::Error::other)?;
        let Some(current) = backlight.raw() else {
            continue;
        };
        let target = {
            let mut levels = levels.lock().unwrap_or_else(PoisonError::into_inner);
            match message {
                Message::BrightnessSet { level, window } => {
                    levels.set(current, backlight.raw_for(level), window)
                }
                Message::BrightnessRelease => levels.release(current),
                _ => return Err(io::Error::other("record for another endpoint")),
            }
        };
        if let Some(raw) = target {
            if let Err(error) = backlight.write(raw, bus) {
                eprintln!("droidloom-devices: {error}");
            }
        }
    }
}

/// Reads until Android closes, for a host without a backlight.
fn drain(socket: &SeqPacket) -> io::Result<()> {
    let mut bytes = vec![0; MAX_RECORD];
    loop {
        match socket.receive_record_into(&mut bytes) {
            Ok(_) => {}
            Err(IpcError::PeerClosed) => return Ok(()),
            Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_level_goes_back_when_released() {
        let mut levels = Levels::default();
        assert_eq!(levels.set(400, 8190, true), Some(8190));
        // A second window's level keeps the first one's starting point.
        assert_eq!(levels.set(8190, 6000, true), Some(6000));
        assert!(!levels.observed(6000));
        assert_eq!(levels.release(6000), Some(400));
        assert!(!levels.observed(400));
        assert_eq!(levels.release(400), None);
    }

    #[test]
    fn the_users_change_during_a_window_stays() {
        let mut levels = Levels::default();
        assert_eq!(levels.set(400, 8190, true), Some(8190));
        assert!(levels.observed(3000));
        assert_eq!(levels.release(3000), None);
    }

    #[test]
    fn a_setting_change_ends_the_window_starting_point() {
        let mut levels = Levels::default();
        levels.set(400, 8190, true);
        assert_eq!(levels.set(8190, 2000, false), Some(2000));
        assert_eq!(levels.release(2000), None);
    }

    #[test]
    fn the_host_level_is_told_once() {
        let mut levels = Levels::default();
        assert!(levels.observed(400));
        assert!(!levels.observed(400));
        assert_eq!(levels.set(400, 400, false), None);
        assert!(!levels.observed(400));
    }

    #[test]
    fn levels_map_to_codes_and_never_off() {
        let backlight = Backlight {
            name: "panel".into(),
            folder: PathBuf::new(),
            max: 8190,
        };
        assert_eq!(backlight.raw_for(0.0), 1);
        assert_eq!(backlight.raw_for(1.0), 8190);
        assert_eq!(backlight.raw_for(0.5), 4095);
        assert!((backlight.level_of(4095) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn the_panels_own_backlight_wins() {
        let root = std::env::temp_dir().join(format!("droidloom-backlight-{}", std::process::id()));
        for (name, kind) in [("acpi_video0", "firmware"), ("amdgpu_bl1", "raw")] {
            let folder = root.join(name);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("max_brightness"), "255\n").unwrap();
            fs::write(folder.join("type"), format!("{kind}\n")).unwrap();
        }
        assert_eq!(Backlight::find(&root).unwrap().name, "amdgpu_bl1");
        fs::remove_dir_all(&root).unwrap();
    }

    /// Runs [`follow`] on a folder as sysfs has it. `play` writes the backlight
    /// as another program does and may answer for Android; what Android heard
    /// comes back.
    fn heard(name: &str, play: impl FnOnce(&dyn Fn(u32), &Mutex<Levels>)) -> Vec<f32> {
        let folder = std::env::temp_dir().join(format!("droidloom-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("brightness"), "100").unwrap();
        let backlight = Backlight {
            name: "panel".into(),
            folder: folder.clone(),
            max: 1000,
        };
        let levels = Mutex::new(Levels::default());
        let (host, android) = SeqPacket::pair().unwrap();
        let event = || {
            // SAFETY: eventfd takes no pointers and returns a new descriptor.
            unsafe {
                OwnedFd::from_raw_fd(libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK))
            }
        };
        let signal = |event: &OwnedFd| {
            let one = 1u64.to_ne_bytes();
            // SAFETY: eight readable bytes to an open eventfd.
            unsafe { libc::write(event.as_raw_fd(), one.as_ptr().cast(), one.len()) };
        };
        let (changed, stop) = (event(), event());
        std::thread::scope(|scope| {
            let follower = scope.spawn(|| {
                let wake = libc::pollfd {
                    fd: changed.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rearm = || {
                    let mut count = [0u8; 8];
                    // SAFETY: eight writable bytes; the descriptor is open.
                    unsafe { libc::read(changed.as_raw_fd(), count.as_mut_ptr().cast(), 8) };
                };
                follow(&backlight, &levels, &host, &stop, wake, rearm)
            });
            std::thread::sleep(Duration::from_millis(50));
            play(
                &|raw| {
                    // In one step, as sysfs shows it: never an empty file.
                    let new = folder.join("new");
                    fs::write(&new, raw.to_string()).unwrap();
                    fs::rename(&new, folder.join("brightness")).unwrap();
                    signal(&changed);
                },
                &levels,
            );
            std::thread::sleep(SETTLED + Duration::from_millis(200));
            signal(&stop);
            follower.join().unwrap().unwrap();
        });
        drop(host);
        fs::remove_dir_all(&folder).unwrap();
        let mut told = Vec::new();
        let mut bytes = vec![0; MAX_RECORD];
        while let Ok(record) = android.receive_record_into(&mut bytes) {
            match Message::decode(record.bytes).unwrap() {
                Message::BrightnessState { level } => told.push(level),
                other => panic!("{other:?}"),
            }
        }
        told
    }

    #[test]
    fn a_fade_is_told_once_with_its_end() {
        let told = heard("fade", |write, _| {
            for step in 1..=40 {
                write(100 + step * 10);
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        // The level Android starts with, then the one the fade ends at.
        assert_eq!(told, [0.1, 0.5]);
    }

    #[test]
    fn what_android_asks_for_while_a_level_settles_replaces_it() {
        let told = heard("replaced", |write, levels| {
            write(300);
            std::thread::sleep(Duration::from_millis(50));
            let raw = levels.lock().unwrap().set(300, 700, false).unwrap();
            write(raw);
        });
        assert_eq!(told, [0.1]);
    }

    #[test]
    fn a_window_that_asks_while_a_level_settles_does_not_replace_it() {
        let told = heard("window", |write, levels| {
            write(300);
            std::thread::sleep(Duration::from_millis(50));
            let raw = levels.lock().unwrap().set(300, 900, true).unwrap();
            write(raw);
            std::thread::sleep(SETTLED + Duration::from_millis(100));
            let raw = levels.lock().unwrap().release(900).unwrap();
            assert_eq!(raw, 300);
            write(raw);
        });
        assert_eq!(told, [0.1, 0.3]);
    }

    #[test]
    fn a_level_only_the_window_saw_is_told() {
        // The window asks before the broker read the host's new level.
        let mut levels = Levels::default();
        assert!(levels.observed(100));
        levels.setting = levels.unheard();
        assert_eq!(levels.set(300, 900, true), Some(900));
        assert!(!levels.observed(900));
        assert_eq!(levels.unheard(), Some(300));
        assert_eq!(levels.release(900), Some(300));
        assert_eq!(levels.unheard(), Some(300));
        levels.setting = Some(300);
        assert_eq!(levels.unheard(), None);
    }

    #[test]
    fn a_window_that_lets_go_while_a_level_settles_leaves_it() {
        let told = heard("release", |write, levels| {
            let raw = levels.lock().unwrap().set(100, 900, true).unwrap();
            write(raw);
            std::thread::sleep(Duration::from_millis(50));
            write(300);
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(levels.lock().unwrap().release(300), None);
        });
        assert_eq!(told, [0.1, 0.3]);
    }

    #[test]
    fn nothing_pending_waits_for_the_next_change() {
        let now = Instant::now();
        let mut pending = Pending::default();
        assert_eq!(pending.timeout(now), -1);
        pending.update(Some(5), now + SETTLED);
        // The same level goes on settling.
        pending.update(Some(5), now + SETTLED * 2);
        assert_eq!(pending.timeout(now), 300);
        assert_eq!(pending.due(now), None);
        assert_eq!(pending.timeout(now + Duration::from_micros(299_500)), 1);
        assert_eq!(pending.due(now + SETTLED), Some(5));
        assert_eq!(pending.timeout(now + SETTLED), -1);
    }
}
