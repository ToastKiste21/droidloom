//! Android's motion sensors from the host's.
//!
//! The accelerometer and the gyroscope are read from the kernel's IIO
//! attributes, one vector at a time and at the rate Android asks for: they
//! need no rights and no buffer, so the host's own sensor service keeps
//! reading the same sensors beside this. The magnetic field comes from
//! steinerd on the system bus, which takes the phone's own field off it, and
//! only from a steinerd that offers it.
//!
//! Android's screen here is the window and never turns, so its axes are not
//! the phone's but the picture's: a phone held sideways shows an upright
//! picture, and x must point to that picture's right edge. The presenter
//! writes how far the panel's picture is turned, and whether the panel is
//! lit, into `display.state`. A turn is spread over [`TURN`], and the
//! gyroscope reports it, so that an attitude Android integrates from the
//! gyroscope turns with the axes.
//!
//! Nothing is read while no sensor is wanted or the panel is dark, as a
//! phone that sleeps delivers no readings of sensors that do not wake it.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{MAX_RECORD, Message, Motion, Sample, Sensor};
use futures_lite::{StreamExt, future};
use zbus::zvariant::{OwnedValue, Value};

const IIO: &str = "/sys/bus/iio/devices";
/// The presenter's word on the panel, below `$XDG_RUNTIME_DIR/droidloom`.
const DISPLAY_STATE: &str = "display.state";
const STEINERD: &str = "org.steinerd";
const STEINERD_PATH: &str = "/org/steinerd";
const STEINERD_INTERFACE: &str = "org.steinerd.Sensors1";
/// The claim that has steinerd read the magnetometer.
const COMPASS: &str = "compass";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Fastest reading of an IIO sensor, µs: each costs three transfers.
const FASTEST_US: u32 = 10_000;
/// steinerd reads the magnetometer 20 times a second.
const FIELD_US: u32 = 50_000;
/// Slowest reading, µs: a slower request runs at this.
const SLOWEST_US: u32 = 1_000_000;
/// Readings due this close together, ns, are taken together.
const TOGETHER_NS: i64 = 1_000_000;
/// How long the axes take to follow a turned picture, ns.
const TURN_NS: i64 = 200_000_000;
/// How long a sensor or service that failed is left alone, ns.
const RETRY_NS: i64 = 1_000_000_000;

fn now_ns() -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is writable; CLOCK_BOOTTIME exists on every kernel here.
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut time) };
    time.tv_sec * 1_000_000_000 + time.tv_nsec
}

fn read<T: std::str::FromStr>(path: &Path) -> Option<T> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A mount matrix as IIO writes it, chip axes to device axes.
fn matrix(text: &str) -> Option<[[f32; 3]; 3]> {
    let mut rows = [[0.0; 3]; 3];
    let mut lines = text.trim().split(';');
    for row in &mut rows {
        let mut cells = lines.next()?.split(',');
        for cell in row.iter_mut() {
            *cell = cells.next()?.trim().parse().ok()?;
        }
        if cells.next().is_some() {
            return None;
        }
    }
    lines.next().is_none().then_some(rows)
}

/// A three-axis IIO sensor, its attributes held open.
struct Iio {
    name: String,
    raw: [File; 3],
    scale: [f32; 3],
    mount: [[f32; 3]; 3],
    /// Readings a second the chip takes, where the driver says.
    rate: Option<f32>,
}

impl Iio {
    /// The first device below `root` with the axes `prefix` names.
    fn find(root: &Path, prefix: &str) -> Option<Self> {
        let mut folders: Vec<PathBuf> = fs::read_dir(root)
            .ok()?
            .filter_map(|entry| Some(entry.ok()?.path()))
            .collect();
        folders.sort();
        folders.iter().find_map(|folder| Self::open(folder, prefix))
    }

    fn open(folder: &Path, prefix: &str) -> Option<Self> {
        let axis = |axis: char| File::open(folder.join(format!("in_{prefix}_{axis}_raw"))).ok();
        let raw = [axis('x')?, axis('y')?, axis('z')?];
        let shared = read(&folder.join(format!("in_{prefix}_scale"))).unwrap_or(1.0);
        let scale =
            |axis: char| read(&folder.join(format!("in_{prefix}_{axis}_scale"))).unwrap_or(shared);
        let mount = [
            format!("in_{prefix}_mount_matrix"),
            "in_mount_matrix".into(),
            "mount_matrix".into(),
        ]
        .iter()
        .find_map(|name| fs::read_to_string(folder.join(name)).ok())
        .and_then(|text| matrix(&text))
        .unwrap_or([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);
        Some(Self {
            name: read(&folder.join("name")).unwrap_or_default(),
            raw,
            scale: [scale('x'), scale('y'), scale('z')],
            mount,
            rate: read(&folder.join(format!("in_{prefix}_sampling_frequency")))
                .or_else(|| read(&folder.join("sampling_frequency"))),
        })
    }

    /// One reading in the device's axes.
    fn read(&self) -> io::Result<[f32; 3]> {
        let mut chip = [0.0; 3];
        for ((value, file), scale) in chip.iter_mut().zip(&self.raw).zip(self.scale) {
            let mut bytes = [0; 24];
            // The attribute is read anew at each read from its start.
            let length = file.read_at(&mut bytes, 0)?;
            let raw: f32 = std::str::from_utf8(&bytes[..length])
                .ok()
                .and_then(|text| text.trim().parse().ok())
                .ok_or_else(|| io::Error::other("reading is not a number"))?;
            *value = raw * scale;
        }
        Ok(self
            .mount
            .map(|row| row[0] * chip[0] + row[1] * chip[1] + row[2] * chip[2]))
    }

    fn sensor(&self, kind: Motion) -> Sensor {
        let resolution = self.scale.into_iter().fold(0.0, f32::max);
        // Microseconds of a rate in Hz: positive and far below u32's end.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let chip_us = self
            .rate
            .filter(|rate| *rate > 0.0)
            .map_or(FASTEST_US, |rate| (1e6 / rate).ceil() as u32);
        Sensor {
            kind,
            name: self.name.clone(),
            // The registers are signed 16-bit numbers.
            max_range: resolution * f32::from(i16::MAX),
            resolution,
            min_period_us: chip_us.clamp(FASTEST_US, SLOWEST_US),
        }
    }
}

/// What the presenter says about the panel. Without its word, a lit panel
/// that is not turned.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Display {
    lit: bool,
    /// How far the picture is turned on the panel, counterclockwise, in
    /// radians: a phone with its left edge up shows it a quarter turned.
    turn: f32,
}

impl Display {
    const UNKNOWN: Self = Self {
        lit: true,
        turn: 0.0,
    };

    /// `on 90`: lit or not, and the output's transform in degrees.
    fn parse(text: &str) -> Option<Self> {
        let (power, turn) = text.trim().split_once(' ')?;
        let lit = match power {
            "on" => true,
            "off" => false,
            _ => return None,
        };
        let degrees: f32 = match turn {
            "0" => 0.0,
            "90" => 90.0,
            "180" => 180.0,
            "270" => -90.0,
            _ => return None,
        };
        Some(Self {
            lit,
            turn: degrees.to_radians(),
        })
    }
}

/// The presenter's file, and a descriptor that is readable when it changed.
struct DisplayState {
    path: PathBuf,
    changes: Option<OwnedFd>,
}

impl DisplayState {
    fn follow(folder: &Path) -> Self {
        let changes = std::ffi::CString::new(folder.as_os_str().as_bytes())
            .ok()
            .and_then(|folder| {
                // SAFETY: inotify_init1 takes no pointers; the result is checked.
                let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
                if raw < 0 {
                    return None;
                }
                // SAFETY: a new descriptor nothing else owns.
                let changes = unsafe { OwnedFd::from_raw_fd(raw) };
                // SAFETY: a terminated path and an open inotify descriptor.
                let watch =
                    unsafe { libc::inotify_add_watch(raw, folder.as_ptr(), libc::IN_MOVED_TO) };
                (watch >= 0).then_some(changes)
            });
        Self {
            path: folder.join(DISPLAY_STATE),
            changes,
        }
    }

    fn read(&self) -> Display {
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| Display::parse(&text))
            .unwrap_or(Display::UNKNOWN)
    }

    /// Takes the waiting changes; the file is read whichever they are.
    fn drain(&self) {
        let Some(changes) = &self.changes else { return };
        let mut bytes = [0u8; 4096];
        // SAFETY: the buffer is writable for its length; the descriptor is
        // open and does not block.
        while unsafe { libc::read(changes.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) } > 0
        {
        }
    }
}

/// How the axes follow the picture.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Axes {
    from: f32,
    to: f32,
    since: i64,
}

impl Axes {
    fn at_rest(turn: f32) -> Self {
        Self {
            from: turn,
            to: turn,
            since: 0,
        }
    }

    /// The angle at `time`, not wrapped, so that it never jumps.
    fn angle(&self, time: i64) -> f32 {
        // At most TURN_NS: exact enough in f32.
        #[allow(clippy::cast_precision_loss)]
        let share = ((time - self.since).clamp(0, TURN_NS) as f32) / TURN_NS as f32;
        self.from + (self.to - self.from) * share
    }

    /// Goes to `turn` the short way round, starting at `time`.
    fn turn_to(&mut self, turn: f32, time: i64) {
        use std::f32::consts::{PI, TAU};
        let from = self.angle(time);
        // In (-180, 180] degrees, a hair past it still a half turn.
        let way = PI - (PI - (turn - from) + 1e-3).rem_euclid(TAU) + 1e-3;
        *self = Self {
            from,
            to: from + way,
            since: time,
        };
    }
}

/// `v` along axes turned `angle` counterclockwise about z.
fn turned(v: [f32; 3], angle: f32) -> [f32; 3] {
    let (sin, cos) = angle.sin_cos();
    [v[0] * cos + v[1] * sin, v[1] * cos - v[0] * sin, v[2]]
}

/// One IIO sensor Android can run.
struct Stream {
    kind: Motion,
    device: Option<Iio>,
    /// Zero while off.
    period: i64,
    next: i64,
    /// Time and axes of the last reading, for the turn the gyroscope reports.
    last: Option<(i64, f32)>,
    failed: bool,
}

impl Stream {
    fn new(kind: Motion, prefix: &str) -> Self {
        Self {
            kind,
            device: Iio::find(Path::new(IIO), prefix),
            period: 0,
            next: 0,
            last: None,
            failed: false,
        }
    }

    fn set(&mut self, period_us: u32, time: i64) {
        let period = match &self.device {
            Some(device) if period_us != 0 => {
                i64::from(period_us.clamp(device.sensor(self.kind).min_period_us, SLOWEST_US))
            }
            _ => 0,
        } * 1000;
        if period != self.period {
            self.period = period;
            self.restart(time);
        }
    }

    fn restart(&mut self, time: i64) {
        self.next = time;
        self.last = None;
    }

    fn running(&self) -> bool {
        self.period != 0
    }

    /// A reading if one is due. A reader that fell behind goes on from now.
    fn poll(&mut self, axes: &Axes) -> Option<Sample> {
        let start = now_ns();
        if !self.running() || self.next > start + TOGETHER_NS {
            return None;
        }
        let read = self.device.as_ref()?.read();
        let end = now_ns();
        self.next += self.period;
        if self.next < end {
            self.next = end + self.period;
        }
        let value = match read {
            Ok(value) => value,
            Err(error) => {
                if !self.failed {
                    eprintln!("droidloom-devices: no {:?} reading: {error}", self.kind);
                }
                self.failed = true;
                self.next = end + RETRY_NS;
                self.last = None;
                return None;
            }
        };
        self.failed = false;
        let time = start + (end - start) / 2;
        let angle = axes.angle(time);
        let mut value = turned(value, angle);
        if self.kind == Motion::Gyroscope {
            if let Some((before, was)) = self.last {
                // Milliseconds to a second: exact enough in f32.
                #[allow(clippy::cast_precision_loss)]
                let seconds = (time - before).max(1) as f32 / 1e9;
                value[2] += (angle - was) / seconds;
            }
        }
        self.last = Some((time, angle));
        Some(Sample {
            kind: self.kind,
            time_ns: time,
            value,
            accuracy: 3,
        })
    }
}

/// What steinerd says about the magnetic field.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Field {
    /// µT along the device's axes.
    value: Option<[f32; 3]>,
    accuracy: u8,
}

/// Takes a change in; true when it brought a reading.
fn apply(field: &mut Field, changed: &HashMap<&str, Value<'_>>) -> bool {
    if let Some(accuracy) = changed
        .get("HeadingAccuracy")
        .and_then(|value| u8::try_from(value).ok())
    {
        field.accuracy = accuracy.min(3);
    }
    let Some((x, y, z)) = changed
        .get("MagneticField")
        .and_then(|value| <(f64, f64, f64)>::try_from(value.try_clone().ok()?).ok())
    else {
        return false;
    };
    // µT of a phone's magnetometer: a few thousand at most.
    #[allow(clippy::cast_possible_truncation)]
    let value = [x as f32, y as f32, z as f32];
    // steinerd's word for no reading: before the first, or put to rest.
    if value == [0.0; 3] {
        return false;
    }
    field.value = Some(value);
    true
}

enum Event {
    Changed(Option<zbus::fdo::PropertiesChanged>),
    Owner(Option<Option<zbus::names::UniqueName<'static>>>),
    Cancel,
}

/// Holds steinerd's compass until `cancel`, giving `report` each reading.
async fn hold(
    cancel: &async_channel::Receiver<()>,
    report: &dyn Fn(&Field) -> bool,
) -> zbus::Result<()> {
    let connection = zbus::connection::Builder::system()?
        .method_timeout(CALL_TIMEOUT)
        .build()
        .await?;
    let sensors =
        zbus::Proxy::new(&connection, STEINERD, STEINERD_PATH, STEINERD_INTERFACE).await?;
    let properties = zbus::fdo::PropertiesProxy::new(&connection, STEINERD, STEINERD_PATH).await?;
    let mut changes = properties.receive_properties_changed().await?;
    let mut owners = sensors.receive_owner_changed().await?;
    sensors.call_method("Claim", &(COMPASS,)).await?;
    let mut field = Field::default();
    loop {
        let event = future::race(
            future::race(async { Event::Changed(changes.next().await) }, async {
                Event::Owner(owners.next().await)
            }),
            async {
                let _ = cancel.recv().await;
                Event::Cancel
            },
        )
        .await;
        match event {
            Event::Changed(Some(signal)) => {
                let Ok(args) = signal.args() else { continue };
                if args.interface_name.as_str() == STEINERD_INTERFACE
                    && apply(&mut field, args.changed_properties())
                    && !report(&field)
                {
                    break;
                }
            }
            // steinerd came back without the claim: take it again.
            Event::Owner(Some(Some(_))) => {
                sensors.call_method("Claim", &(COMPASS,)).await?;
            }
            Event::Owner(Some(None)) => {}
            Event::Changed(None) | Event::Owner(None) => {
                return Err(zbus::Error::Failure("system bus connection ended".into()));
            }
            Event::Cancel => break,
        }
    }
    // Leaving the bus ends the claim too; Release says so at once. The
    // connection goes with its last user: closed before them, their match
    // rules' removal would hang on it and keep its socket open.
    let _ = sensors.call_method("Release", &(COMPASS,)).await;
    Ok(())
}

/// steinerd's compass, held while this lives.
struct FieldHold {
    cancel: async_channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl FieldHold {
    fn start(socket: &Arc<SeqPacket>, angle: &Arc<AtomicU32>) -> io::Result<Self> {
        let (cancel, cancelled) = async_channel::bounded(1);
        let (socket, angle) = (Arc::clone(socket), Arc::clone(angle));
        let thread = std::thread::Builder::new()
            .name("magnetic-field".into())
            .spawn(move || {
                let report = |field: &Field| {
                    let Some(value) = field.value else {
                        return true;
                    };
                    let angle = f32::from_bits(angle.load(Ordering::Relaxed));
                    send(
                        &socket,
                        &Message::SensorsSamples(vec![Sample {
                            kind: Motion::Magnetometer,
                            time_ns: now_ns(),
                            value: turned(value, angle),
                            accuracy: field.accuracy,
                        }]),
                    )
                    .is_ok()
                };
                while let Err(error) = future::block_on(hold(&cancelled, &report)) {
                    eprintln!("droidloom-devices: no magnetic field from steinerd: {error}");
                    let cancelled = future::block_on(future::or(
                        async {
                            let _ = cancelled.recv().await;
                            true
                        },
                        async {
                            async_io::Timer::after(CALL_TIMEOUT).await;
                            false
                        },
                    ));
                    if cancelled {
                        return;
                    }
                }
            })?;
        Ok(Self {
            cancel,
            thread: Some(thread),
        })
    }
}

impl Drop for FieldHold {
    fn drop(&mut self) {
        let _ = self.cancel.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether steinerd offers the magnetic field.
fn steinerd_has_field() -> bool {
    let has = || -> zbus::Result<bool> {
        let connection = zbus::blocking::connection::Builder::system()?
            .method_timeout(CALL_TIMEOUT)
            .build()?;
        let value: OwnedValue = connection
            .call_method(
                Some(STEINERD),
                STEINERD_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(STEINERD_INTERFACE, "HasMagneticField"),
            )?
            .body()
            .deserialize()?;
        bool::try_from(value).map_err(zbus::Error::from)
    };
    // A host without steinerd, or with an older one: no magnetometer.
    has().unwrap_or(false)
}

fn list(streams: &[Stream]) -> Vec<Sensor> {
    let mut sensors: Vec<Sensor> = streams
        .iter()
        .filter_map(|stream| Some(stream.device.as_ref()?.sensor(stream.kind)))
        .collect();
    // steinerd reads the field from the same IIO device.
    if let Some(device) = Iio::find(Path::new(IIO), "magn").filter(|_| steinerd_has_field()) {
        // IIO counts gauss, Android µT.
        let own = device.sensor(Motion::Magnetometer);
        sensors.push(Sensor {
            max_range: own.max_range * 100.0,
            resolution: own.resolution * 100.0,
            min_period_us: FIELD_US,
            ..own
        });
    }
    sensors
}

fn send(socket: &SeqPacket, message: &Message) -> io::Result<()> {
    socket
        .send_record(&message.encode(), &[])
        .map_err(io::Error::other)
}

/// Waits for Android, the presenter or `until`; says which of the first two.
fn wait(socket: &SeqPacket, display: &DisplayState, until: Option<i64>) -> io::Result<[bool; 2]> {
    let mut fds = [
        libc::pollfd {
            fd: socket.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            // poll skips a negative descriptor.
            fd: display.changes.as_ref().map_or(-1, AsRawFd::as_raw_fd),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let left = until.map(|until| {
        let left = (until - now_ns()).max(0);
        libc::timespec {
            tv_sec: left / 1_000_000_000,
            tv_nsec: left % 1_000_000_000,
        }
    });
    let timeout = left.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: two valid pollfds, a timeout that is null or lives here, and no
    // signal mask.
    if unsafe { libc::ppoll(fds.as_mut_ptr(), 2, timeout, std::ptr::null()) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok([false; 2]);
        }
        return Err(error);
    }
    Ok([fds[0].revents != 0, fds[1].revents != 0])
}

fn state_folder() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("droidloom")
}

/// Serves one connection of Android's sensor service.
pub fn serve(socket: &Arc<SeqPacket>) -> io::Result<()> {
    let mut bytes = vec![0; MAX_RECORD];
    let mut streams = [
        Stream::new(Motion::Accelerometer, "accel"),
        Stream::new(Motion::Gyroscope, "anglvel"),
    ];
    let state = DisplayState::follow(&state_folder());
    let mut display = state.read();
    let mut axes = Axes::at_rest(display.turn);
    let angle = Arc::new(AtomicU32::new(display.turn.to_bits()));
    let mut want_field = false;
    let mut field: Option<FieldHold> = None;
    loop {
        if want_field && display.lit {
            if field.is_none() {
                field = Some(FieldHold::start(socket, &angle)?);
            }
        } else {
            field = None;
        }
        let next = streams
            .iter()
            .filter(|stream| display.lit && stream.running())
            .map(|stream| stream.next)
            .min();
        let [asked, changed] = wait(socket, &state, next)?;
        let time = now_ns();
        if changed {
            state.drain();
            let now = state.read();
            if now.lit && !display.lit {
                // As after a sleep: no reading stands for the time between.
                streams.iter_mut().for_each(|stream| stream.restart(time));
                axes = Axes::at_rest(now.turn);
            } else if (now.turn - display.turn).abs() > f32::EPSILON {
                axes.turn_to(now.turn, time);
            }
            display = now;
        }
        if asked {
            let record = match socket.receive_record_into(&mut bytes) {
                Ok(record) => record,
                Err(IpcError::PeerClosed) => return Ok(()),
                Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(io::Error::other(error)),
            };
            match Message::decode(record.bytes).map_err(io::Error::other)? {
                Message::SensorsQuery => send(socket, &Message::SensorsList(list(&streams)))?,
                Message::SensorsRates([0, 0, 0]) => return Ok(()),
                Message::SensorsRates(periods) => {
                    for stream in &mut streams {
                        stream.set(periods[stream.kind.index()], time);
                    }
                    want_field = periods[Motion::Magnetometer.index()] != 0;
                }
                _ => return Err(io::Error::other("record for another endpoint")),
            }
        }
        if !display.lit {
            continue;
        }
        let samples: Vec<Sample> = streams
            .iter_mut()
            .filter_map(|stream| stream.poll(&axes))
            .collect();
        // The field's thread turns its readings with the same axes; with no
        // other sensor running nothing wakes this one, and it takes the end.
        let moving = streams.iter().any(Stream::running);
        let shown = if moving {
            axes.angle(now_ns())
        } else {
            axes.to
        };
        angle.store(shown.to_bits(), Ordering::Relaxed);
        if !samples.is_empty() {
            send(socket, &Message::SensorsSamples(samples))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUARTER: f32 = std::f32::consts::FRAC_PI_2;
    const UP: f32 = 9.8;

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-3)
    }

    /// Gravity points up in the picture however the phone is held: Denial
    /// turns the output by 90 with the left edge up, by 270 with the right.
    #[test]
    fn up_stays_up_in_the_picture() {
        for (state, device) in [
            ("on 0", [0.0, UP, 0.0]),
            ("on 90", [-UP, 0.0, 0.0]),
            ("on 180", [0.0, -UP, 0.0]),
            ("on 270", [UP, 0.0, 0.0]),
        ] {
            let display = Display::parse(state).unwrap();
            let shown = turned(device, display.turn);
            assert!(close(shown, [0.0, UP, 0.0]), "{state}: {shown:?}");
        }
    }

    #[test]
    fn display_states_parse() {
        assert_eq!(
            Display::parse("off 270\n"),
            Some(Display {
                lit: false,
                turn: -QUARTER
            })
        );
        assert_eq!(Display::parse("on 45"), None);
        assert_eq!(Display::parse("maybe 0"), None);
        assert_eq!(Display::parse(""), None);
    }

    #[test]
    fn axes_turn_the_short_way() {
        let quarter = |n: f32| n * QUARTER;
        for (from, to, way) in [
            (0.0, quarter(1.0), 1.0),
            (0.0, quarter(-1.0), -1.0),
            (quarter(1.0), quarter(-1.0), 2.0),
            (quarter(-1.0), quarter(2.0), -1.0),
            (quarter(2.0), quarter(-1.0), 1.0),
        ] {
            let mut axes = Axes::at_rest(from);
            axes.turn_to(to, 0);
            let went = axes.angle(TURN_NS) - axes.angle(0);
            assert!(
                (went.abs() - quarter(way).abs()).abs() < 1e-3 && (way == 2.0 || went * way > 0.0),
                "{from} to {to} went {went}"
            );
            let half = axes.angle(TURN_NS / 2) - from;
            assert!((half - went / 2.0).abs() < 1e-3);
            assert_eq!(axes.angle(TURN_NS), axes.angle(TURN_NS * 9));
        }
    }

    /// A folder with an IIO device as the kernel shows it.
    fn device(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("droidloom-sensors-{name}-{}", std::process::id()));
        let folder = root.join("iio:device0");
        fs::create_dir_all(&folder).unwrap();
        for (file, text) in files {
            fs::write(folder.join(file), text).unwrap();
        }
        root
    }

    #[test]
    fn iio_readings_come_in_the_devices_axes() {
        // opal's accelerometer, standing on its left edge.
        let root = device(
            "accel",
            &[
                ("name", "lsm6dso_accel\n"),
                ("in_accel_x_raw", "-16382\n"),
                ("in_accel_y_raw", "10\n"),
                ("in_accel_z_raw", "0\n"),
                ("in_accel_scale", "0.000598205\n"),
                ("sampling_frequency", "104.000000\n"),
                ("mount_matrix", "-1, 0, 0; 0, -1, 0; 0, 0, 1\n"),
            ],
        );
        assert!(Iio::find(&root, "anglvel").is_none());
        let accel = Iio::find(&root, "accel").unwrap();
        assert!(close(accel.read().unwrap(), [9.7998, -0.006, 0.0]));
        let sensor = accel.sensor(Motion::Accelerometer);
        assert_eq!(sensor.name, "lsm6dso_accel");
        assert_eq!(sensor.min_period_us, FASTEST_US);
        assert!((sensor.max_range - 19.6).abs() < 0.01);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_slow_chip_is_not_read_faster_than_it_measures() {
        let root = device(
            "gyro",
            &[
                ("in_anglvel_x_raw", "0"),
                ("in_anglvel_y_raw", "0"),
                ("in_anglvel_z_raw", "0"),
                ("in_anglvel_scale", "0.001"),
                ("sampling_frequency", "26.0"),
            ],
        );
        let gyro = Iio::find(&root, "anglvel").unwrap();
        assert_eq!(gyro.sensor(Motion::Gyroscope).min_period_us, 38_462);
        fs::remove_dir_all(root).unwrap();
    }

    /// A phone turned a quarter with the picture following: what Android
    /// integrates from the gyroscope matches the axes' turn.
    #[test]
    fn the_gyroscope_reports_the_turn_of_the_axes() {
        let root = device(
            "turn",
            &[
                ("in_anglvel_x_raw", "0"),
                ("in_anglvel_y_raw", "0"),
                ("in_anglvel_z_raw", "0"),
                ("in_anglvel_scale", "1"),
            ],
        );
        let mut gyro = Stream::new(Motion::Gyroscope, "none");
        gyro.device = Iio::find(&root, "anglvel");
        let mut axes = Axes::at_rest(0.0);
        gyro.set(10_000, now_ns());
        let first = gyro.poll(&axes).unwrap();
        assert!(close(first.value, [0.0; 3]));
        axes.turn_to(QUARTER, now_ns());
        let (mut angle, mut before) = (0.0, first.time_ns);
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(9));
            if let Some(sample) = gyro.poll(&axes) {
                angle += sample.value[2] * (sample.time_ns - before) as f32 / 1e9;
                before = sample.time_ns;
            }
        }
        assert!((angle - QUARTER).abs() < 1e-2, "{angle}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rates_outside_a_sensors_range_run_at_its_nearest() {
        let mut stream = Stream::new(Motion::Gyroscope, "none");
        stream.set(5_000, 7);
        assert!(!stream.running(), "no device, no readings");
        let root = device(
            "rates",
            &[
                ("in_accel_x_raw", "0"),
                ("in_accel_y_raw", "0"),
                ("in_accel_z_raw", "0"),
            ],
        );
        stream.device = Iio::find(&root, "accel");
        for (asked, runs) in [
            (5_000, 10_000),
            (66_667, 66_667),
            (3_000_000, 1_000_000),
            (0, 0),
        ] {
            stream.set(asked, 7);
            assert_eq!(stream.period, runs * 1000);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn steinerds_field_becomes_a_reading() {
        let mut field = Field::default();
        let accuracy = HashMap::from([("HeadingAccuracy", Value::from(2u8))]);
        assert!(!apply(&mut field, &accuracy));
        let reading = HashMap::from([("MagneticField", Value::from((18.0, -1.5, -46.6)))]);
        assert!(apply(&mut field, &reading));
        assert_eq!(
            field,
            Field {
                value: Some([18.0, -1.5, -46.6]),
                accuracy: 2,
            }
        );
    }
}
