//! Android's motion sensors from the host's.
//!
//! The accelerometer and the gyroscope are read from the kernel's IIO
//! attributes, one vector at a time and at the rate Android asks for: they
//! need no rights and no buffer, so the host's own sensor service keeps
//! reading the same sensors beside this. The magnetic field comes from
//! steinerd on the system bus, which takes the phone's own field off it, and
//! only from a steinerd that offers it. So do the light and the step count,
//! which steinerd reads for the desktop too; Android gets them on change.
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
//! phone that sleeps delivers no readings of sensors that do not wake it. The
//! step count alone stays claimed: the chip counts on by itself, and Android
//! hears of new steps only.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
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
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Fastest reading of an IIO sensor, µs: each costs three transfers.
const FASTEST_US: u32 = 10_000;
/// steinerd reads the magnetometer 20 times a second,
const FIELD_US: u32 = 50_000;
/// the light sensor five times,
const LIGHT_US: u32 = 200_000;
/// and the step counter every other second.
const STEPS_US: u32 = 2_000_000;
/// Android wants a largest reading. Outdoors on a bright day.
const LIGHT_MAX: f32 = 100_000.0;
/// A step count is exact in an `f32` up to here.
const STEPS_MAX: f32 = 16_777_216.0;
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
    prefix: &'static str,
    device: Option<Iio>,
    /// Zero while off.
    period: i64,
    next: i64,
    /// Time and axes of the last reading, for the turn the gyroscope reports.
    last: Option<(i64, f32)>,
    failed: bool,
}

impl Stream {
    fn new(kind: Motion, prefix: &'static str) -> Self {
        Self {
            kind,
            prefix,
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
                let again = self.failed;
                if !again {
                    eprintln!("droidloom-devices: no {:?} reading: {error}", self.kind);
                }
                self.failed = true;
                self.next = end + RETRY_NS;
                self.last = None;
                // The device under these files is gone, as when its driver
                // was loaded anew: it is back under others. Looked for at the
                // second try, when udev has set its range, which is read once.
                if again
                    && error.raw_os_error() == Some(libc::ENODEV)
                    && let Some(device) = Iio::find(Path::new(IIO), self.prefix)
                {
                    self.device = Some(device);
                }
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

/// Which of steinerd's readings Android runs.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Offer {
    kind: Motion,
    /// The property that says steinerd has it.
    has: &'static str,
    /// The claim that has steinerd read it.
    claim: &'static str,
    /// The property the reading comes in.
    property: &'static str,
}

const FIELD: Offer = Offer {
    kind: Motion::Magnetometer,
    has: "HasMagneticField",
    claim: "compass",
    property: "MagneticField",
};
const LIGHT: Offer = Offer {
    kind: Motion::Light,
    has: "HasLight",
    claim: "light",
    property: "Light",
};
const STEPS: Offer = Offer {
    kind: Motion::Steps,
    has: "HasSteps",
    claim: "steps",
    property: "Steps",
};

/// What steinerd says about one of them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Reading {
    /// The magnetic field in µT along the device's axes; lux or steps first.
    value: Option<[f32; 3]>,
    accuracy: u8,
}

/// The steps Android has heard of. steinerd counts from zero each time it
/// starts; Android takes a count that went back for a restart of the phone.
#[derive(Debug, Default)]
struct StepTotal {
    last: u64,
    total: u64,
}

static STEP_TOTAL: Mutex<StepTotal> = Mutex::new(StepTotal { last: 0, total: 0 });

impl StepTotal {
    /// The total once steinerd says `count`.
    fn add(&mut self, count: u64) -> u64 {
        self.total += count.checked_sub(self.last).unwrap_or(count);
        self.last = count;
        self.total
    }
}

// µT and lux of a phone's sensors and the steps of its uptime: f32 has room.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn reading_of(kind: Motion, value: &Value<'_>) -> Option<[f32; 3]> {
    match kind {
        Motion::Light => {
            let lux = f64::try_from(value).ok()?;
            // Below zero is steinerd's word for no reading.
            (lux >= 0.0).then_some([(lux as f32).min(LIGHT_MAX), 0.0, 0.0])
        }
        Motion::Steps => {
            let count = u64::try_from(value).ok()?;
            let mut total = STEP_TOTAL.lock().unwrap_or_else(PoisonError::into_inner);
            Some([(total.add(count) as f32).min(STEPS_MAX), 0.0, 0.0])
        }
        _ => {
            let (x, y, z) = <(f64, f64, f64)>::try_from(value.try_clone().ok()?).ok()?;
            let field = [x as f32, y as f32, z as f32];
            // steinerd's word for no reading: before the first, or put to rest.
            (field != [0.0; 3]).then_some(field)
        }
    }
}

/// Takes a change in; true when it brought a reading.
fn apply(offer: Offer, reading: &mut Reading, changed: &HashMap<&str, Value<'_>>) -> bool {
    if let Some(accuracy) = changed
        .get("HeadingAccuracy")
        .and_then(|value| u8::try_from(value).ok())
    {
        reading.accuracy = accuracy.min(3);
    }
    let Some(value) = changed
        .get(offer.property)
        .and_then(|value| reading_of(offer.kind, value))
    else {
        return false;
    };
    // Only the field moves without cease.
    if offer.kind != Motion::Magnetometer && reading.value == Some(value) {
        return false;
    }
    reading.value = Some(value);
    true
}

enum Event {
    Changed(Option<zbus::fdo::PropertiesChanged>),
    Owner(Option<Option<zbus::names::UniqueName<'static>>>),
    Cancel,
}

/// Claims `offer` from steinerd and reports what it says at once: a light or
/// a count that stays the same changes no property.
async fn claim(
    offer: Offer,
    sensors: &zbus::Proxy<'_>,
    properties: &zbus::fdo::PropertiesProxy<'_>,
    reading: &mut Reading,
    report: &dyn Fn(&Reading) -> bool,
) -> zbus::Result<bool> {
    sensors.call_method("Claim", &(offer.claim,)).await?;
    if offer.kind == Motion::Magnetometer {
        return Ok(true);
    }
    let interface = zbus::names::InterfaceName::from_static_str_unchecked(STEINERD_INTERFACE);
    let now = properties.get(interface, offer.property).await?;
    let now = HashMap::from([(offer.property, Value::from(now))]);
    Ok(!apply(offer, reading, &now) || report(reading))
}

/// Holds steinerd's claim until `cancel`, giving `report` each reading.
async fn hold(
    offer: Offer,
    cancel: &async_channel::Receiver<()>,
    report: &dyn Fn(&Reading) -> bool,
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
    let mut reading = Reading::default();
    let mut listening = claim(offer, &sensors, &properties, &mut reading, report).await?;
    while listening {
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
                    && apply(offer, &mut reading, args.changed_properties())
                {
                    listening = report(&reading);
                }
            }
            // steinerd came back without the claim: take it again.
            Event::Owner(Some(Some(_))) => {
                listening = claim(offer, &sensors, &properties, &mut reading, report).await?;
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
    let _ = sensors.call_method("Release", &(offer.claim,)).await;
    Ok(())
}

/// One of steinerd's sensors, held while this lives.
struct Hold {
    cancel: async_channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Hold {
    fn start(offer: Offer, socket: &Arc<SeqPacket>, angle: &Arc<AtomicU32>) -> io::Result<Self> {
        let (cancel, cancelled) = async_channel::bounded(1);
        let (socket, angle) = (Arc::clone(socket), Arc::clone(angle));
        let thread = std::thread::Builder::new()
            .name(offer.claim.into())
            .spawn(move || {
                let report = |reading: &Reading| {
                    let Some(value) = reading.value else {
                        return true;
                    };
                    let (value, accuracy) = if offer.kind == Motion::Magnetometer {
                        let angle = f32::from_bits(angle.load(Ordering::Relaxed));
                        (turned(value, angle), reading.accuracy)
                    } else {
                        (value, 3)
                    };
                    send(
                        &socket,
                        &Message::SensorsSamples(vec![Sample {
                            kind: offer.kind,
                            time_ns: now_ns(),
                            value,
                            accuracy,
                        }]),
                    )
                    .is_ok()
                };
                while let Err(error) = future::block_on(hold(offer, &cancelled, &report)) {
                    eprintln!(
                        "droidloom-devices: no {} from steinerd: {error}",
                        offer.property
                    );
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

impl Drop for Hold {
    fn drop(&mut self) {
        let _ = self.cancel.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A sensor of steinerd's that Android may want, and its hold while it does.
struct Remote {
    offer: Offer,
    /// It runs with the panel dark too.
    dark: bool,
    wanted: bool,
    hold: Option<Hold>,
}

impl Remote {
    fn new(offer: Offer, dark: bool) -> Self {
        Self {
            offer,
            dark,
            wanted: false,
            hold: None,
        }
    }

    fn sync(
        &mut self,
        lit: bool,
        socket: &Arc<SeqPacket>,
        angle: &Arc<AtomicU32>,
    ) -> io::Result<()> {
        if !self.wanted || !(lit || self.dark) {
            self.hold = None;
        } else if self.hold.is_none() {
            self.hold = Some(Hold::start(self.offer, socket, angle)?);
        }
        Ok(())
    }
}

/// Which of these steinerd has.
fn steinerd_offers(offers: &[Offer]) -> Vec<Offer> {
    let has = || -> zbus::Result<HashMap<String, OwnedValue>> {
        let connection = zbus::blocking::connection::Builder::system()?
            .method_timeout(CALL_TIMEOUT)
            .build()?;
        connection
            .call_method(
                Some(STEINERD),
                STEINERD_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &(STEINERD_INTERFACE,),
            )?
            .body()
            .deserialize()
    };
    // A host without steinerd, or with one that knows less: none of them.
    let properties = has().unwrap_or_default();
    offers
        .iter()
        .copied()
        .filter(|offer| {
            properties
                .get(offer.has)
                .and_then(|value| bool::try_from(value).ok())
                .unwrap_or(false)
        })
        .collect()
}

/// The name of the first IIO device with one of these attributes.
fn iio_name(root: &Path, attributes: &[&str]) -> Option<String> {
    let mut folders: Vec<PathBuf> = fs::read_dir(root)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    folders.sort();
    folders
        .iter()
        .find(|folder| attributes.iter().any(|name| folder.join(name).is_file()))
        .and_then(|folder| read(&folder.join("name")))
}

/// A sensor steinerd offers, as Android lists it.
fn offered(offer: Offer) -> Option<Sensor> {
    let root = Path::new(IIO);
    match offer.kind {
        Motion::Magnetometer => {
            // steinerd reads the field from the same IIO device, which counts
            // gauss; Android counts µT.
            let own = Iio::find(root, "magn")?.sensor(offer.kind);
            Some(Sensor {
                max_range: own.max_range * 100.0,
                resolution: own.resolution * 100.0,
                min_period_us: FIELD_US,
                ..own
            })
        }
        Motion::Light => Some(Sensor {
            kind: offer.kind,
            name: iio_name(root, &["in_illuminance_input", "in_illuminance_raw"])
                .unwrap_or_else(|| "Host light sensor".into()),
            max_range: LIGHT_MAX,
            resolution: 0.1,
            min_period_us: LIGHT_US,
        }),
        Motion::Steps => Some(Sensor {
            kind: offer.kind,
            name: "Host step counter".into(),
            max_range: STEPS_MAX,
            resolution: 1.0,
            min_period_us: STEPS_US,
        }),
        Motion::Accelerometer | Motion::Gyroscope => None,
    }
}

fn list(streams: &[Stream]) -> Vec<Sensor> {
    let mut sensors: Vec<Sensor> = streams
        .iter()
        .filter_map(|stream| Some(stream.device.as_ref()?.sensor(stream.kind)))
        .collect();
    let offers = steinerd_offers(&[FIELD, LIGHT, STEPS]);
    sensors.extend(offers.into_iter().filter_map(offered));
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
    let mut remotes = [
        Remote::new(FIELD, false),
        Remote::new(LIGHT, false),
        Remote::new(STEPS, true),
    ];
    loop {
        for remote in &mut remotes {
            remote.sync(display.lit, socket, &angle)?;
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
                Message::SensorsRates(periods) if periods.iter().all(|period| *period == 0) => {
                    return Ok(());
                }
                Message::SensorsRates(periods) => {
                    for stream in &mut streams {
                        stream.set(periods[stream.kind.index()], time);
                    }
                    for remote in &mut remotes {
                        remote.wanted = periods[remote.offer.kind.index()] != 0;
                    }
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
        let mut field = Reading::default();
        let accuracy = HashMap::from([("HeadingAccuracy", Value::from(2u8))]);
        assert!(!apply(FIELD, &mut field, &accuracy));
        let reading = HashMap::from([("MagneticField", Value::from((18.0, -1.5, -46.6)))]);
        assert!(apply(FIELD, &mut field, &reading));
        assert_eq!(
            field,
            Reading {
                value: Some([18.0, -1.5, -46.6]),
                accuracy: 2,
            }
        );
        // A still phone: the same field is a new reading.
        assert!(apply(FIELD, &mut field, &reading));
        let rest = HashMap::from([("MagneticField", Value::from((0.0, 0.0, 0.0)))]);
        assert!(!apply(FIELD, &mut field, &rest));
    }

    #[test]
    fn light_and_steps_are_told_on_change() {
        let mut light = Reading::default();
        for (lux, told) in [(-1.0, false), (0.0, true), (12.5, true), (12.5, false)] {
            let changed = HashMap::from([("Light", Value::from(lux))]);
            assert_eq!(apply(LIGHT, &mut light, &changed), told, "{lux}");
        }
        assert_eq!(light.value, Some([12.5, 0.0, 0.0]));
        let mut steps = Reading::default();
        for (count, told) in [(0u64, true), (0, false), (7, true)] {
            let changed = HashMap::from([("Steps", Value::from(count))]);
            assert_eq!(apply(STEPS, &mut steps, &changed), told, "{count}");
        }
        assert_eq!(steps.value, Some([7.0, 0.0, 0.0]));
        // Another sensor's change is none of theirs.
        let other = HashMap::from([("Light", Value::from(3.0))]);
        assert!(!apply(STEPS, &mut steps, &other));
    }

    #[test]
    fn steps_never_go_back() {
        let mut total = StepTotal::default();
        // steinerd starts again after 30 and counts 5 more.
        let heard = [12, 30, 30, 0, 5].map(|count| total.add(count));
        assert_eq!(heard, [12, 30, 30, 30, 35]);
    }

    #[test]
    fn the_light_sensor_has_the_chips_name() {
        let root = device(
            "light",
            &[("name", "tsl2522\n"), ("in_illuminance_input", "3.2\n")],
        );
        let wanted = ["in_illuminance_input", "in_illuminance_raw"];
        assert_eq!(iio_name(&root, &wanted).as_deref(), Some("tsl2522"));
        assert_eq!(iio_name(&root, &["in_steps_input"]), None);
        fs::remove_dir_all(root).unwrap();
    }
}
