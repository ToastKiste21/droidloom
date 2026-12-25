//! Records between Android's haptics, camera, fingerprint, GNSS, sensor,
//! infrared and NFC services and the host user's device broker, one per
//! `SOCK_SEQPACKET` packet, little-endian.
//!
//! Every record starts with [`MAGIC`] and a 32-bit kind. Haptics are fire and
//! forget except the query; the camera list and connect each get one reply.
//! A camera watch gets the list at once and again whenever it changes, until
//! the connection closes. A camera session is braun's own socket, or one
//! speaking braun's protocol, passed beside [`Message::CameraSession`].
//! A fingerprint query gets one reply; a verification sends events until one
//! that ends it ([`Scan::ends`]), also after a cancel.
//! Location runs from [`Message::LocationStart`] to [`Message::LocationStop`]
//! or the connection's end; meanwhile the broker sends the engine's state on
//! each change and every fix.
//! Motion sensors: [`Message::SensorsQuery`] gets one [`Message::SensorsList`].
//! [`Message::SensorsRates`] says which sensors run and how fast, as a whole
//! each time; the broker sends [`Message::SensorsSamples`] until the rates are
//! all zero or the connection ends.
//!
//! Each infrared signal gets one reply, once it is over.
//!
//! The camera provider asks for the host's flash light with
//! [`Message::TorchQuery`] and sets it with [`Message::TorchSet`], each with one
//! reply. The light goes out with the connection that lit it.
//!
//! Bluetooth is a controller of the broker's own: after
//! [`Message::BluetoothOpen`] and [`Message::BluetoothReady`] both sides send
//! HCI packets as [`Message::BluetoothPacket`] until the connection ends.
//!
//! The NFC HAL sends [`Message::NfcCard`] when a card newly comes to the phone,
//! on a connection of its own that it closes at once. Nothing about the card
//! leaves Android, so the record has no fields, and there is no reply.
//!
//! Credential prompts go the other way, from root's supervisor to the broker
//! on their own socket: [`Message::CredentialAsk`] shows the host's sheet, the
//! broker sends what the user typed as [`Message::CredentialSecret`] until the
//! supervisor closes it, or [`Message::CredentialCancelled`] when the user
//! closed it. [`Message::CredentialOpened`] says the user turned from the
//! fingerprint to the sheet. A compositor without the sheet gets
//! [`Message::CredentialNoSheet`] back, and the supervisor asks polkit instead.
//!
//! Volume and brightness come from Droidloom's `SystemUI` through
//! `system_server`'s host channels, on one socket each. The broker sends the
//! host's level when Android connects and on every change made on the host;
//! Android sends its own changes. A level is 0 to 1: the volume as the host's
//! mixers show it (the cube root of the linear gain), the brightness as a
//! share of the backlight's range.

use std::fmt;

/// First bytes of every record.
pub const MAGIC: [u8; 8] = *b"DLDEV001";
/// Most steps in one haptic pattern, as hapticd takes them.
pub const MAX_STEPS: usize = 64;
/// Longest haptic pattern, as hapticd takes it.
pub const MAX_PATTERN_MS: u32 = 30_000;
/// Most cameras one list carries.
pub const MAX_CAMERAS: usize = 16;
/// Longest camera id, name or failure text.
pub const MAX_TEXT: usize = 256;
/// Most enrolled fingers one reader reports.
pub const MAX_FINGERS: usize = 16;
/// Longest PIN or password.
pub const MAX_SECRET: usize = 1024;
/// Most satellite signals one record carries.
pub const MAX_SATELLITES: usize = 128;
/// Most sensors one list, and most readings one record carries.
pub const MAX_SENSORS: usize = 16;
/// Most light and dark times in one infrared signal.
pub const MAX_TIMES: usize = 2000;
/// Longest HCI packet: more than either side's buffers take.
pub const MAX_PACKET: usize = 1100;
/// Largest record either side sends.
pub const MAX_RECORD: usize = 8192;

const HAPTICS_QUERY: u32 = 1;
const HAPTICS_DEVICE: u32 = 2;
const HAPTICS_PLAY: u32 = 3;
const HAPTICS_STOP: u32 = 4;
const CAMERA_LIST: u32 = 16;
const CAMERA_CAMERAS: u32 = 17;
const CAMERA_CONNECT: u32 = 18;
const CAMERA_SESSION: u32 = 19;
const CAMERA_UNAVAILABLE: u32 = 20;
const CAMERA_WATCH: u32 = 21;
const TORCH_QUERY: u32 = 22;
const TORCH_LIGHT: u32 = 23;
const TORCH_SET: u32 = 24;
const TORCH_DONE: u32 = 25;
const FINGERPRINT_QUERY: u32 = 32;
const FINGERPRINT_READER: u32 = 33;
const FINGERPRINT_VERIFY: u32 = 34;
const FINGERPRINT_CANCEL: u32 = 35;
const FINGERPRINT_SCAN: u32 = 36;
const CREDENTIAL_ASK: u32 = 48;
const CREDENTIAL_SECRET: u32 = 49;
const CREDENTIAL_WRONG: u32 = 50;
const CREDENTIAL_CANCELLED: u32 = 51;
const CREDENTIAL_CLOSE: u32 = 52;
const CREDENTIAL_OPENED: u32 = 53;
const CREDENTIAL_NO_SHEET: u32 = 54;
const LOCATION_START: u32 = 64;
const LOCATION_STOP: u32 = 65;
const LOCATION_STATE: u32 = 66;
const LOCATION_FIX: u32 = 67;
const LOCATION_SATELLITES: u32 = 68;
const VOLUME_SET: u32 = 80;
const VOLUME_STATE: u32 = 81;
const VOLUME_UNAVAILABLE: u32 = 82;
const BRIGHTNESS_SET: u32 = 96;
const BRIGHTNESS_RELEASE: u32 = 97;
const BRIGHTNESS_STATE: u32 = 98;
const BRIGHTNESS_UNAVAILABLE: u32 = 99;
const SENSORS_QUERY: u32 = 112;
const SENSORS_LIST: u32 = 113;
const SENSORS_RATES: u32 = 114;
const SENSORS_SAMPLES: u32 = 115;
const INFRARED_SEND: u32 = 128;
const INFRARED_SENT: u32 = 129;
const BLUETOOTH_OPEN: u32 = 144;
const BLUETOOTH_READY: u32 = 145;
const BLUETOOTH_PACKET: u32 = 146;
/// Also written out in the NFC HAL (`android/aosp-patches/0051-st-nfc-card-sign.patch`).
const NFC_CARD: u32 = 160;

/// One step of a haptic pattern: `intensity` from 0 to 1 for `ms`; 0 is a pause.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Step {
    /// Milliseconds.
    pub ms: u32,
    /// Strength, 0 to 1.
    pub intensity: f32,
}

/// Which way a camera looks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Facing {
    /// Toward the user.
    Front,
    /// Away from the user.
    Back,
    /// Plugged in.
    External,
}

/// One host camera, as braun describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Camera {
    /// braun's id.
    pub id: String,
    /// Model name.
    pub name: String,
    /// Which way it looks.
    pub facing: Facing,
    /// Full frame width, upright.
    pub width: u32,
    /// Full frame height, upright.
    pub height: u32,
    /// The main camera's zoom that shows what this one does; 0 when unknown.
    pub zoom: f32,
    /// It can focus.
    pub lens: bool,
}

/// What happened during a fingerprint verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scan {
    /// A finger is on the reader.
    Touch,
    /// The finger left.
    Lift,
    /// The reader could not read that touch; it listens again.
    Retry,
    /// The finger is one of the user's. Ends the verification.
    Match,
    /// The finger is not one of the user's; the reader listens again.
    NoMatch,
    /// The reader is gone, busy or failed. Ends the verification.
    Unavailable,
    /// Android cancelled. Ends the verification.
    Cancelled,
}

impl Scan {
    /// No further event of this verification follows.
    pub fn ends(self) -> bool {
        matches!(self, Scan::Match | Scan::Unavailable | Scan::Cancelled)
    }
}

const SCANS: [Scan; 7] = [
    Scan::Touch,
    Scan::Lift,
    Scan::Retry,
    Scan::Match,
    Scan::NoMatch,
    Scan::Unavailable,
    Scan::Cancelled,
];

/// What the host's GNSS engine does, as dmail's `Location1.State` says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Engine {
    /// Nobody asks.
    Off,
    /// Running, no fix yet.
    Searching,
    /// The last fix is current.
    Fixed,
    /// No GNSS engine, the modem failed, or dmail is not there.
    Unavailable,
}

const ENGINES: [Engine; 4] = [
    Engine::Off,
    Engine::Searching,
    Engine::Fixed,
    Engine::Unavailable,
];

/// One position of the host's GNSS engine.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fix {
    /// Degrees.
    pub latitude: f64,
    /// Degrees.
    pub longitude: f64,
    /// Horizontal accuracy in metres.
    pub accuracy: f64,
    /// Metres above the WGS 84 ellipsoid.
    pub altitude: Option<f64>,
    /// Metres a second.
    pub speed: Option<f64>,
    /// Degrees from true north.
    pub heading: Option<f64>,
    /// Metres, one standard deviation, as the two below; `accuracy` is
    /// the radius of 68%.
    pub vertical_accuracy: Option<f64>,
    /// Metres a second.
    pub speed_accuracy: Option<f64>,
    /// Degrees.
    pub heading_accuracy: Option<f64>,
    /// When the engine computed it, Unix milliseconds.
    pub time_ms: i64,
    /// Satellites it used.
    pub satellites: u32,
}

/// A motion sensor. All three measure along the axes of the picture the
/// phone shows: x to its right edge, y to its top edge, z out of the screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Motion {
    /// m/s², gravity included: about +9.8 along the axis that points up.
    Accelerometer,
    /// rad/s, counterclockwise looking down each axis.
    Gyroscope,
    /// µT, the phone's own field taken off as far as the host knows it.
    Magnetometer,
    /// Lux, in the first value. Sent when it changes.
    Light,
    /// Steps counted since the host began, in the first value. Sent when it
    /// changes.
    Steps,
}

impl Motion {
    /// How many kinds there are.
    pub const COUNT: usize = 5;
    /// Every sensor, in the order [`Message::SensorsRates`] has them.
    pub const ALL: [Motion; Motion::COUNT] = [
        Motion::Accelerometer,
        Motion::Gyroscope,
        Motion::Magnetometer,
        Motion::Light,
        Motion::Steps,
    ];

    /// Its place in [`Motion::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }
}

/// A motion sensor the host has.
#[derive(Clone, Debug, PartialEq)]
pub struct Sensor {
    /// What it measures.
    pub kind: Motion,
    /// The host's name for it.
    pub name: String,
    /// Largest value it reads, in its unit.
    pub max_range: f32,
    /// Smallest step between two values.
    pub resolution: f32,
    /// Shortest time between two readings, µs.
    pub min_period_us: u32,
}

/// One reading of a motion sensor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// Which sensor.
    pub kind: Motion,
    /// When it was read, `CLOCK_BOOTTIME` in ns, which the cell shares.
    pub time_ns: i64,
    /// Along x, y and z, in its unit; a sensor of one value has it first.
    pub value: [f32; 3],
    /// 0 unreliable, 1 low, 2 medium, 3 high.
    pub accuracy: u8,
}

/// A satellite system.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Constellation {
    /// GPS.
    Gps,
    /// GLONASS.
    Glonass,
    /// Galileo.
    Galileo,
    /// China's BDS.
    Beidou,
    /// QZSS.
    Qzss,
    /// SBAS.
    Sbas,
    /// India's `NavIC` (IRNSS).
    Navic,
}

const CONSTELLATIONS: [Constellation; 7] = [
    Constellation::Gps,
    Constellation::Glonass,
    Constellation::Galileo,
    Constellation::Beidou,
    Constellation::Qzss,
    Constellation::Sbas,
    Constellation::Navic,
];

/// One signal of one satellite, as the host's engine lists it.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // The engine's flags, as Android takes them.
pub struct Satellite {
    /// Its system.
    pub constellation: Constellation,
    /// Its number within the system: PRN, or the GLONASS slot (1–24) or
    /// frequency channel plus 100 (93–106).
    pub number: u16,
    /// The band, such as `L1 C/A`, `L5`, `G1` or `E5a`; empty when unknown.
    pub band: String,
    /// Carrier frequency, Hz.
    pub frequency: Option<f64>,
    /// Carrier to noise density, dB-Hz, while heard.
    pub cn0: Option<f32>,
    /// Degrees above the horizon.
    pub elevation: Option<f32>,
    /// Degrees from true north.
    pub azimuth: Option<f32>,
    /// The engine hears it.
    pub tracked: bool,
    /// The last fix used it.
    pub used: bool,
    /// The engine holds its ephemeris.
    pub ephemeris: bool,
    /// The engine holds its almanac.
    pub almanac: bool,
}

/// A record.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    /// Android asks whether the host has a vibrator.
    HapticsQuery,
    /// The host's default vibrator.
    HapticsDevice {
        /// There is one.
        present: bool,
        /// It takes strengths between off and full.
        intensity: bool,
    },
    /// Play this pattern now, replacing the one playing.
    HapticsPlay(Vec<Step>),
    /// Stop the pattern playing.
    HapticsStop,
    /// Android asks for the host's cameras.
    CameraList,
    /// The host's cameras.
    Cameras(Vec<Camera>),
    /// Android asks for a braun session.
    CameraConnect,
    /// A braun session; its socket travels beside this record.
    CameraSession,
    /// No session, and why.
    CameraUnavailable(String),
    /// Android asks for the host's cameras now and on every change: a
    /// camera plugged in or unplugged.
    CameraWatch,
    /// Android asks for the host's flash light.
    TorchQuery,
    /// The host's flash light.
    TorchLight {
        /// Its brightest level; 0 on a host without one.
        max: u32,
        /// The level the host itself lights it at, 1 to `max`.
        usual: u32,
    },
    /// Light it at this level, or put it out at 0. It also goes out with the
    /// connection.
    TorchSet {
        /// 0 to `max`.
        level: u32,
    },
    /// Reply to [`Message::TorchSet`].
    TorchDone {
        /// The host did it.
        done: bool,
    },
    /// Android asks for the host's fingerprint reader.
    FingerprintQuery,
    /// The host's fingerprint reader.
    FingerprintReader {
        /// There is one.
        present: bool,
        /// The fingers the user enrolled, by fprintd's names.
        fingers: Vec<String>,
    },
    /// Start one verification against the user's enrolled fingers.
    FingerprintVerify,
    /// Stop the verification running.
    FingerprintCancel,
    /// An event of the verification running.
    FingerprintScan(Scan),
    /// Ask the user for their screen lock on behalf of an app.
    CredentialAsk {
        /// The app's name.
        app: String,
        /// What the app asked with; may be empty.
        title: String,
        /// May be empty.
        description: String,
        /// The PIN can prove the user.
        pin: bool,
        /// The app also takes a fingerprint for this prompt.
        fingerprint: bool,
    },
    /// What the user typed: the PIN, or else the account password.
    CredentialSecret {
        /// It is the PIN.
        pin: bool,
        /// The bytes typed; wiped by whoever drops them.
        secret: Vec<u8>,
    },
    /// It did not prove the user; ask again after `retry_ms`.
    CredentialWrong {
        /// Milliseconds to wait first, or 0.
        retry_ms: u32,
    },
    /// The user closed the sheet.
    CredentialCancelled,
    /// The user turned from the fingerprint to the sheet: the fingerprint
    /// stops, as for Android's own button to the screen lock.
    CredentialOpened,
    /// The compositor has no sheet for credentials: Denial's
    /// `denial_user_verifier_v1` is missing.
    CredentialNoSheet,
    /// Close the sheet: `accepted` when the credential proved the user.
    CredentialClose {
        /// The user proved themself.
        accepted: bool,
    },
    /// Android wants positions until [`Message::LocationStop`].
    LocationStart,
    /// Android no longer wants positions.
    LocationStop,
    /// The engine's state, sent at the start and on each change.
    LocationState {
        /// What it does.
        engine: Engine,
        /// Satellites the last fix used.
        used: u32,
        /// Satellites heard now.
        tracked: u32,
    },
    /// A new fix.
    LocationFix(Fix),
    /// Every satellite signal the engine lists, sent on each change.
    LocationSatellites(Vec<Satellite>),
    /// Android changed its media volume: set the host's default output.
    VolumeSet {
        /// 0 to 1, as the host's mixers show it.
        level: f32,
        /// Muted.
        muted: bool,
    },
    /// The host's default output, at the start and on each change.
    VolumeState {
        /// 0 to 1, as the host's mixers show it.
        level: f32,
        /// Muted.
        muted: bool,
    },
    /// The host has no default output.
    VolumeUnavailable,
    /// Android changed the screen's brightness: set the host's backlight.
    BrightnessSet {
        /// 0 to 1 of the backlight's range.
        level: f32,
        /// An app's window asks for it while it shows, as a video player
        /// does; [`Message::BrightnessRelease`] ends it.
        window: bool,
    },
    /// No window asks for a brightness any more: the host goes back to the
    /// level before the first window's, unless the user changed it meanwhile.
    BrightnessRelease,
    /// The host's backlight, at the start and on each change.
    BrightnessState {
        /// 0 to 1 of the backlight's range.
        level: f32,
    },
    /// The host has no backlight.
    BrightnessUnavailable,
    /// Which motion sensors does the host have?
    SensorsQuery,
    /// Reply to [`Message::SensorsQuery`].
    SensorsList(Vec<Sensor>),
    /// Time between two readings in µs for each of [`Motion::ALL`], 0 for a
    /// sensor that is off. All zero ends the session.
    SensorsRates([u32; Motion::COUNT]),
    /// Readings, in the order they were taken.
    SensorsSamples(Vec<Sample>),
    /// Send this infrared signal.
    InfraredSend {
        /// Hz.
        carrier: u32,
        /// Microseconds, in turn with and without light; light first.
        pattern: Vec<u32>,
    },
    /// The signal is over.
    InfraredSent {
        /// The host sent it.
        sent: bool,
    },
    /// Android's Bluetooth stack starts.
    BluetoothOpen,
    /// The broker's controller takes commands.
    BluetoothReady,
    /// An HCI packet, either way.
    BluetoothPacket {
        /// The H4 number of its kind: 1 command, 2 ACL data, 4 event.
        kind: u8,
        /// The packet after that number.
        data: Vec<u8>,
    },
    /// A card newly came to the phone.
    NfcCard,
}

/// A record that does not decode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invalid(&'static str);

impl fmt::Display for Invalid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid device record: {}", self.0)
    }
}

impl std::error::Error for Invalid {}

struct Writer(Vec<u8>);

impl Writer {
    fn new(kind: u32) -> Self {
        let mut bytes = Vec::with_capacity(64);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&kind.to_le_bytes());
        Self(bytes)
    }
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }
    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn f32(&mut self, value: f32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn f64(&mut self, value: f64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn i64(&mut self, value: i64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
    /// NaN stands for none.
    fn maybe_f32(&mut self, value: Option<f32>) {
        self.f32(value.unwrap_or(f32::NAN));
    }
    fn satellites(&mut self, satellites: &[Satellite]) {
        let satellites = &satellites[..satellites.len().min(MAX_SATELLITES)];
        // MAX_SATELLITES fits a u32.
        #[allow(clippy::cast_possible_truncation)]
        self.u32(satellites.len() as u32);
        for satellite in satellites {
            // CONSTELLATIONS has seven entries.
            #[allow(clippy::cast_possible_truncation)]
            self.u8(CONSTELLATIONS
                .iter()
                .position(|known| *known == satellite.constellation)
                .unwrap_or(0) as u8);
            self.u16(satellite.number);
            self.text(&satellite.band);
            self.maybe_f64(satellite.frequency);
            self.maybe_f32(satellite.cn0);
            self.maybe_f32(satellite.elevation);
            self.maybe_f32(satellite.azimuth);
            self.u8(u8::from(satellite.tracked)
                | u8::from(satellite.used) << 1
                | u8::from(satellite.ephemeris) << 2
                | u8::from(satellite.almanac) << 3);
        }
    }
    /// NaN stands for none.
    fn maybe_f64(&mut self, value: Option<f64>) {
        self.f64(value.unwrap_or(f64::NAN));
    }
    fn text(&mut self, value: &str) {
        let mut end = value.len().min(MAX_TEXT);
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        // MAX_TEXT fits a u16.
        #[allow(clippy::cast_possible_truncation)]
        self.0.extend_from_slice(&(end as u16).to_le_bytes());
        self.0.extend_from_slice(&value.as_bytes()[..end]);
    }
    fn secret(&mut self, value: &[u8]) {
        let value = &value[..value.len().min(MAX_SECRET)];
        // MAX_SECRET fits a u16.
        #[allow(clippy::cast_possible_truncation)]
        self.0
            .extend_from_slice(&(value.len() as u16).to_le_bytes());
        self.0.extend_from_slice(value);
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Invalid> {
        let (head, rest) = self.0.split_at_checked(N).ok_or(Invalid("short"))?;
        self.0 = rest;
        Ok(head.try_into().expect("split at N"))
    }
    fn u8(&mut self) -> Result<u8, Invalid> {
        Ok(self.take::<1>()?[0])
    }
    fn u32(&mut self) -> Result<u32, Invalid> {
        self.take().map(u32::from_le_bytes)
    }
    fn f32(&mut self) -> Result<f32, Invalid> {
        let value = f32::from_le_bytes(self.take()?);
        value
            .is_finite()
            .then_some(value)
            .ok_or(Invalid("not a number"))
    }
    /// A level from 0 to 1.
    fn level(&mut self) -> Result<f32, Invalid> {
        let value = self.f32()?;
        (0.0..=1.0)
            .contains(&value)
            .then_some(value)
            .ok_or(Invalid("level outside 0 to 1"))
    }
    fn f64(&mut self) -> Result<f64, Invalid> {
        let value = f64::from_le_bytes(self.take()?);
        value
            .is_finite()
            .then_some(value)
            .ok_or(Invalid("not a number"))
    }
    fn maybe_f64(&mut self) -> Result<Option<f64>, Invalid> {
        let value = f64::from_le_bytes(self.take()?);
        if value.is_nan() {
            return Ok(None);
        }
        value
            .is_finite()
            .then_some(Some(value))
            .ok_or(Invalid("infinite"))
    }
    fn i64(&mut self) -> Result<i64, Invalid> {
        self.take().map(i64::from_le_bytes)
    }
    fn u16(&mut self) -> Result<u16, Invalid> {
        self.take().map(u16::from_le_bytes)
    }
    fn maybe_f32(&mut self) -> Result<Option<f32>, Invalid> {
        let value = f32::from_le_bytes(self.take()?);
        if value.is_nan() {
            return Ok(None);
        }
        value
            .is_finite()
            .then_some(Some(value))
            .ok_or(Invalid("infinite"))
    }
    fn satellites(&mut self) -> Result<Vec<Satellite>, Invalid> {
        let count = self.count(MAX_SATELLITES)?;
        (0..count).map(|_| self.satellite()).collect()
    }
    fn satellite(&mut self) -> Result<Satellite, Invalid> {
        let constellation = *CONSTELLATIONS
            .get(usize::from(self.u8()?))
            .ok_or(Invalid("unknown constellation"))?;
        let number = self.u16()?;
        let band = self.text()?;
        let frequency = self.maybe_f64()?;
        let cn0 = self.maybe_f32()?;
        let elevation = self.maybe_f32()?;
        let azimuth = self.maybe_f32()?;
        let flags = self.u8()?;
        Ok(Satellite {
            constellation,
            number,
            band,
            frequency,
            cn0,
            elevation,
            azimuth,
            tracked: flags & 1 != 0,
            used: flags & 2 != 0,
            ephemeris: flags & 4 != 0,
            almanac: flags & 8 != 0,
        })
    }
    fn text(&mut self) -> Result<String, Invalid> {
        let length = usize::from(u16::from_le_bytes(self.take()?));
        if length > MAX_TEXT {
            return Err(Invalid("text too long"));
        }
        let (head, rest) = self.0.split_at_checked(length).ok_or(Invalid("short"))?;
        self.0 = rest;
        String::from_utf8(head.to_vec()).map_err(|_| Invalid("text not UTF-8"))
    }
    /// Everything left, `most` bytes at most.
    fn rest(&mut self, most: usize) -> Result<Vec<u8>, Invalid> {
        if self.0.len() > most {
            return Err(Invalid("too long"));
        }
        Ok(std::mem::take(&mut self.0).to_vec())
    }
    fn secret(&mut self) -> Result<Vec<u8>, Invalid> {
        let length = usize::from(u16::from_le_bytes(self.take()?));
        if length > MAX_SECRET {
            return Err(Invalid("secret too long"));
        }
        let (head, rest) = self.0.split_at_checked(length).ok_or(Invalid("short"))?;
        self.0 = rest;
        Ok(head.to_vec())
    }
    fn fix(&mut self) -> Result<Fix, Invalid> {
        let fix = Fix {
            latitude: self.f64()?,
            longitude: self.f64()?,
            accuracy: self.f64()?,
            altitude: self.maybe_f64()?,
            speed: self.maybe_f64()?,
            heading: self.maybe_f64()?,
            vertical_accuracy: self.maybe_f64()?,
            speed_accuracy: self.maybe_f64()?,
            heading_accuracy: self.maybe_f64()?,
            time_ms: self.i64()?,
            satellites: self.u32()?,
        };
        if !(-90.0..=90.0).contains(&fix.latitude)
            || !(-180.0..=180.0).contains(&fix.longitude)
            || fix.accuracy < 0.0
        {
            return Err(Invalid("position out of range"));
        }
        Ok(fix)
    }
    fn count(&mut self, most: usize) -> Result<usize, Invalid> {
        usize::try_from(self.u32()?)
            .ok()
            .filter(|count| *count <= most)
            .ok_or(Invalid("too many"))
    }
    fn motion(&mut self) -> Result<Motion, Invalid> {
        Motion::ALL
            .get(usize::from(self.u8()?))
            .copied()
            .ok_or(Invalid("unknown sensor"))
    }
    fn end(&self) -> Result<(), Invalid> {
        self.0
            .is_empty()
            .then_some(())
            .ok_or(Invalid("trailing bytes"))
    }
}

/// Whether hapticd takes this pattern: 1 to 64 steps, at most 30 s.
pub fn valid_pattern(steps: &[Step]) -> bool {
    !steps.is_empty()
        && steps.len() <= MAX_STEPS
        && steps
            .iter()
            .all(|step| step.intensity.is_finite() && (0.0..=1.0).contains(&step.intensity))
        && steps
            .iter()
            .try_fold(0u32, |total, step| total.checked_add(step.ms))
            .is_some_and(|total| total > 0 && total <= MAX_PATTERN_MS)
}

impl Message {
    /// The record's bytes.
    #[allow(clippy::too_many_lines)] // One arm for each record kind.
    pub fn encode(&self) -> Vec<u8> {
        let writer = match self {
            Message::HapticsQuery => Writer::new(HAPTICS_QUERY),
            Message::HapticsDevice { present, intensity } => {
                let mut writer = Writer::new(HAPTICS_DEVICE);
                writer.u8(u8::from(*present));
                writer.u8(u8::from(*intensity));
                writer
            }
            Message::HapticsPlay(steps) => {
                let mut writer = Writer::new(HAPTICS_PLAY);
                let steps = &steps[..steps.len().min(MAX_STEPS)];
                // MAX_STEPS fits a u32.
                #[allow(clippy::cast_possible_truncation)]
                writer.u32(steps.len() as u32);
                for step in steps {
                    writer.u32(step.ms);
                    writer.f32(step.intensity);
                }
                writer
            }
            Message::HapticsStop => Writer::new(HAPTICS_STOP),
            Message::CameraList => Writer::new(CAMERA_LIST),
            Message::Cameras(cameras) => {
                let mut writer = Writer::new(CAMERA_CAMERAS);
                let cameras = &cameras[..cameras.len().min(MAX_CAMERAS)];
                #[allow(clippy::cast_possible_truncation)]
                writer.u32(cameras.len() as u32);
                for camera in cameras {
                    writer.text(&camera.id);
                    writer.text(&camera.name);
                    writer.u8(match camera.facing {
                        Facing::Front => 0,
                        Facing::Back => 1,
                        Facing::External => 2,
                    });
                    writer.u8(u8::from(camera.lens));
                    writer.u32(camera.width);
                    writer.u32(camera.height);
                    writer.f32(camera.zoom);
                }
                writer
            }
            Message::CameraConnect => Writer::new(CAMERA_CONNECT),
            Message::CameraSession => Writer::new(CAMERA_SESSION),
            Message::CameraWatch => Writer::new(CAMERA_WATCH),
            Message::TorchQuery => Writer::new(TORCH_QUERY),
            Message::TorchLight { max, usual } => {
                let mut writer = Writer::new(TORCH_LIGHT);
                writer.u32(*max);
                writer.u32(*usual);
                writer
            }
            Message::TorchSet { level } => {
                let mut writer = Writer::new(TORCH_SET);
                writer.u32(*level);
                writer
            }
            Message::TorchDone { done } => {
                let mut writer = Writer::new(TORCH_DONE);
                writer.u8(u8::from(*done));
                writer
            }
            Message::CameraUnavailable(reason) => {
                let mut writer = Writer::new(CAMERA_UNAVAILABLE);
                writer.text(reason);
                writer
            }
            Message::FingerprintQuery => Writer::new(FINGERPRINT_QUERY),
            Message::FingerprintReader { present, fingers } => {
                let mut writer = Writer::new(FINGERPRINT_READER);
                writer.u8(u8::from(*present));
                let fingers = &fingers[..fingers.len().min(MAX_FINGERS)];
                // MAX_FINGERS fits a u32.
                #[allow(clippy::cast_possible_truncation)]
                writer.u32(fingers.len() as u32);
                for finger in fingers {
                    writer.text(finger);
                }
                writer
            }
            Message::FingerprintVerify => Writer::new(FINGERPRINT_VERIFY),
            Message::FingerprintCancel => Writer::new(FINGERPRINT_CANCEL),
            Message::FingerprintScan(scan) => {
                let mut writer = Writer::new(FINGERPRINT_SCAN);
                // SCANS has seven entries.
                #[allow(clippy::cast_possible_truncation)]
                writer.u8(SCANS.iter().position(|known| known == scan).unwrap_or(0) as u8);
                writer
            }
            Message::CredentialAsk {
                app,
                title,
                description,
                pin,
                fingerprint,
            } => {
                let mut writer = Writer::new(CREDENTIAL_ASK);
                writer.text(app);
                writer.text(title);
                writer.text(description);
                writer.u8(u8::from(*pin));
                writer.u8(u8::from(*fingerprint));
                writer
            }
            Message::CredentialSecret { pin, secret } => {
                let mut writer = Writer::new(CREDENTIAL_SECRET);
                writer.u8(u8::from(*pin));
                writer.secret(secret);
                writer
            }
            Message::CredentialWrong { retry_ms } => {
                let mut writer = Writer::new(CREDENTIAL_WRONG);
                writer.u32(*retry_ms);
                writer
            }
            Message::CredentialCancelled => Writer::new(CREDENTIAL_CANCELLED),
            Message::CredentialOpened => Writer::new(CREDENTIAL_OPENED),
            Message::CredentialNoSheet => Writer::new(CREDENTIAL_NO_SHEET),
            Message::CredentialClose { accepted } => {
                let mut writer = Writer::new(CREDENTIAL_CLOSE);
                writer.u8(u8::from(*accepted));
                writer
            }
            Message::LocationStart => Writer::new(LOCATION_START),
            Message::LocationStop => Writer::new(LOCATION_STOP),
            Message::LocationState {
                engine,
                used,
                tracked,
            } => {
                let mut writer = Writer::new(LOCATION_STATE);
                // ENGINES has four entries.
                #[allow(clippy::cast_possible_truncation)]
                writer.u8(ENGINES
                    .iter()
                    .position(|known| known == engine)
                    .unwrap_or(3) as u8);
                writer.u32(*used);
                writer.u32(*tracked);
                writer
            }
            Message::LocationFix(fix) => {
                let mut writer = Writer::new(LOCATION_FIX);
                writer.f64(fix.latitude);
                writer.f64(fix.longitude);
                writer.f64(fix.accuracy);
                writer.maybe_f64(fix.altitude);
                writer.maybe_f64(fix.speed);
                writer.maybe_f64(fix.heading);
                writer.maybe_f64(fix.vertical_accuracy);
                writer.maybe_f64(fix.speed_accuracy);
                writer.maybe_f64(fix.heading_accuracy);
                writer.i64(fix.time_ms);
                writer.u32(fix.satellites);
                writer
            }
            Message::LocationSatellites(satellites) => {
                let mut writer = Writer::new(LOCATION_SATELLITES);
                writer.satellites(satellites);
                writer
            }
            Message::VolumeSet { level, muted } | Message::VolumeState { level, muted } => {
                let mut writer = Writer::new(if matches!(self, Message::VolumeSet { .. }) {
                    VOLUME_SET
                } else {
                    VOLUME_STATE
                });
                writer.f32(*level);
                writer.u8(u8::from(*muted));
                writer
            }
            Message::VolumeUnavailable => Writer::new(VOLUME_UNAVAILABLE),
            Message::BrightnessSet { level, window } => {
                let mut writer = Writer::new(BRIGHTNESS_SET);
                writer.f32(*level);
                writer.u8(u8::from(*window));
                writer
            }
            Message::BrightnessRelease => Writer::new(BRIGHTNESS_RELEASE),
            Message::BrightnessState { level } => {
                let mut writer = Writer::new(BRIGHTNESS_STATE);
                writer.f32(*level);
                writer
            }
            Message::BrightnessUnavailable => Writer::new(BRIGHTNESS_UNAVAILABLE),
            Message::SensorsQuery => Writer::new(SENSORS_QUERY),
            Message::SensorsList(sensors) => {
                let mut writer = Writer::new(SENSORS_LIST);
                let sensors = &sensors[..sensors.len().min(MAX_SENSORS)];
                // MAX_SENSORS fits a u32.
                #[allow(clippy::cast_possible_truncation)]
                writer.u32(sensors.len() as u32);
                for sensor in sensors {
                    writer.u8(sensor.kind as u8);
                    writer.text(&sensor.name);
                    writer.f32(sensor.max_range);
                    writer.f32(sensor.resolution);
                    writer.u32(sensor.min_period_us);
                }
                writer
            }
            Message::SensorsRates(periods) => {
                let mut writer = Writer::new(SENSORS_RATES);
                for period in periods {
                    writer.u32(*period);
                }
                writer
            }
            Message::SensorsSamples(samples) => {
                let mut writer = Writer::new(SENSORS_SAMPLES);
                let samples = &samples[..samples.len().min(MAX_SENSORS)];
                // MAX_SENSORS fits a u32.
                #[allow(clippy::cast_possible_truncation)]
                writer.u32(samples.len() as u32);
                for sample in samples {
                    writer.u8(sample.kind as u8);
                    writer.u8(sample.accuracy);
                    writer.i64(sample.time_ns);
                    for value in sample.value {
                        writer.f32(value);
                    }
                }
                writer
            }
            Message::InfraredSend { carrier, pattern } => {
                let mut writer = Writer::new(INFRARED_SEND);
                writer.u32(*carrier);
                let pattern = &pattern[..pattern.len().min(MAX_TIMES)];
                // MAX_TIMES fits a u32.
                #[allow(clippy::cast_possible_truncation)]
                writer.u32(pattern.len() as u32);
                for time in pattern {
                    writer.u32(*time);
                }
                writer
            }
            Message::BluetoothOpen => Writer::new(BLUETOOTH_OPEN),
            Message::BluetoothReady => Writer::new(BLUETOOTH_READY),
            Message::NfcCard => Writer::new(NFC_CARD),
            Message::BluetoothPacket { kind, data } => {
                let mut writer = Writer::new(BLUETOOTH_PACKET);
                writer.u8(*kind);
                writer
                    .0
                    .extend_from_slice(&data[..data.len().min(MAX_PACKET)]);
                writer
            }
            Message::InfraredSent { sent } => {
                let mut writer = Writer::new(INFRARED_SENT);
                writer.u8(u8::from(*sent));
                writer
            }
        };
        writer.0
    }

    /// The record in `bytes`.
    ///
    /// # Errors
    /// A record of another protocol, an unknown kind, or one whose fields do
    /// not fit their bounds.
    #[allow(clippy::too_many_lines)] // One arm for each record kind.
    pub fn decode(bytes: &[u8]) -> Result<Self, Invalid> {
        let mut reader = Reader(bytes);
        if reader.take::<8>()? != MAGIC {
            return Err(Invalid("not a device record"));
        }
        let message = match reader.u32()? {
            HAPTICS_QUERY => Message::HapticsQuery,
            HAPTICS_DEVICE => Message::HapticsDevice {
                present: reader.u8()? != 0,
                intensity: reader.u8()? != 0,
            },
            HAPTICS_PLAY => {
                let count = reader.count(MAX_STEPS)?;
                let mut steps = Vec::with_capacity(count);
                for _ in 0..count {
                    steps.push(Step {
                        ms: reader.u32()?,
                        intensity: reader.f32()?,
                    });
                }
                if !valid_pattern(&steps) {
                    return Err(Invalid("pattern out of bounds"));
                }
                Message::HapticsPlay(steps)
            }
            HAPTICS_STOP => Message::HapticsStop,
            CAMERA_LIST => Message::CameraList,
            CAMERA_CAMERAS => {
                let count = reader.count(MAX_CAMERAS)?;
                let mut cameras = Vec::with_capacity(count);
                for _ in 0..count {
                    cameras.push(Camera {
                        id: reader.text()?,
                        name: reader.text()?,
                        facing: match reader.u8()? {
                            0 => Facing::Front,
                            1 => Facing::Back,
                            2 => Facing::External,
                            _ => return Err(Invalid("unknown facing")),
                        },
                        lens: reader.u8()? != 0,
                        width: reader.u32()?,
                        height: reader.u32()?,
                        zoom: reader.f32()?,
                    });
                }
                Message::Cameras(cameras)
            }
            CAMERA_CONNECT => Message::CameraConnect,
            CAMERA_SESSION => Message::CameraSession,
            CAMERA_WATCH => Message::CameraWatch,
            TORCH_QUERY => Message::TorchQuery,
            TORCH_LIGHT => Message::TorchLight {
                max: reader.u32()?,
                usual: reader.u32()?,
            },
            TORCH_SET => Message::TorchSet {
                level: reader.u32()?,
            },
            TORCH_DONE => Message::TorchDone {
                done: reader.u8()? != 0,
            },
            CAMERA_UNAVAILABLE => Message::CameraUnavailable(reader.text()?),
            FINGERPRINT_QUERY => Message::FingerprintQuery,
            FINGERPRINT_READER => {
                let present = reader.u8()? != 0;
                let count = reader.count(MAX_FINGERS)?;
                let mut fingers = Vec::with_capacity(count);
                for _ in 0..count {
                    fingers.push(reader.text()?);
                }
                Message::FingerprintReader { present, fingers }
            }
            FINGERPRINT_VERIFY => Message::FingerprintVerify,
            FINGERPRINT_CANCEL => Message::FingerprintCancel,
            FINGERPRINT_SCAN => Message::FingerprintScan(
                *SCANS
                    .get(usize::from(reader.u8()?))
                    .ok_or(Invalid("unknown scan"))?,
            ),
            CREDENTIAL_ASK => Message::CredentialAsk {
                app: reader.text()?,
                title: reader.text()?,
                description: reader.text()?,
                pin: reader.u8()? != 0,
                fingerprint: reader.u8()? != 0,
            },
            CREDENTIAL_SECRET => Message::CredentialSecret {
                pin: reader.u8()? != 0,
                secret: reader.secret()?,
            },
            CREDENTIAL_WRONG => Message::CredentialWrong {
                retry_ms: reader.u32()?,
            },
            CREDENTIAL_CANCELLED => Message::CredentialCancelled,
            CREDENTIAL_OPENED => Message::CredentialOpened,
            CREDENTIAL_NO_SHEET => Message::CredentialNoSheet,
            CREDENTIAL_CLOSE => Message::CredentialClose {
                accepted: reader.u8()? != 0,
            },
            LOCATION_START => Message::LocationStart,
            LOCATION_STOP => Message::LocationStop,
            LOCATION_STATE => Message::LocationState {
                engine: *ENGINES
                    .get(usize::from(reader.u8()?))
                    .ok_or(Invalid("unknown engine state"))?,
                used: reader.u32()?,
                tracked: reader.u32()?,
            },
            LOCATION_FIX => Message::LocationFix(reader.fix()?),
            LOCATION_SATELLITES => Message::LocationSatellites(reader.satellites()?),
            VOLUME_SET => Message::VolumeSet {
                level: reader.level()?,
                muted: reader.u8()? != 0,
            },
            VOLUME_STATE => Message::VolumeState {
                level: reader.level()?,
                muted: reader.u8()? != 0,
            },
            VOLUME_UNAVAILABLE => Message::VolumeUnavailable,
            BRIGHTNESS_SET => Message::BrightnessSet {
                level: reader.level()?,
                window: reader.u8()? != 0,
            },
            BRIGHTNESS_RELEASE => Message::BrightnessRelease,
            BRIGHTNESS_STATE => Message::BrightnessState {
                level: reader.level()?,
            },
            BRIGHTNESS_UNAVAILABLE => Message::BrightnessUnavailable,
            SENSORS_QUERY => Message::SensorsQuery,
            SENSORS_LIST => {
                let count = reader.count(MAX_SENSORS)?;
                Message::SensorsList(
                    (0..count)
                        .map(|_| {
                            Ok(Sensor {
                                kind: reader.motion()?,
                                name: reader.text()?,
                                max_range: reader.f32()?,
                                resolution: reader.f32()?,
                                min_period_us: reader.u32()?,
                            })
                        })
                        .collect::<Result<_, Invalid>>()?,
                )
            }
            SENSORS_RATES => {
                let mut periods = [0; Motion::COUNT];
                for period in &mut periods {
                    *period = reader.u32()?;
                }
                Message::SensorsRates(periods)
            }
            SENSORS_SAMPLES => {
                let count = reader.count(MAX_SENSORS)?;
                Message::SensorsSamples(
                    (0..count)
                        .map(|_| {
                            let kind = reader.motion()?;
                            let accuracy = reader.u8()?;
                            if accuracy > 3 {
                                return Err(Invalid("unknown accuracy"));
                            }
                            Ok(Sample {
                                kind,
                                time_ns: reader.i64()?,
                                value: [reader.f32()?, reader.f32()?, reader.f32()?],
                                accuracy,
                            })
                        })
                        .collect::<Result<_, Invalid>>()?,
                )
            }
            INFRARED_SEND => {
                let carrier = reader.u32()?;
                let count = reader.count(MAX_TIMES)?;
                let pattern = (0..count)
                    .map(|_| reader.u32())
                    .collect::<Result<Vec<_>, _>>()?;
                if pattern.is_empty() || pattern.contains(&0) {
                    return Err(Invalid("signal out of bounds"));
                }
                Message::InfraredSend { carrier, pattern }
            }
            BLUETOOTH_OPEN => Message::BluetoothOpen,
            BLUETOOTH_READY => Message::BluetoothReady,
            NFC_CARD => Message::NfcCard,
            BLUETOOTH_PACKET => Message::BluetoothPacket {
                kind: reader.u8()?,
                data: reader.rest(MAX_PACKET)?,
            },
            INFRARED_SENT => Message::InfraredSent {
                sent: reader.u8()? != 0,
            },
            _ => return Err(Invalid("unknown kind")),
        };
        reader.end()?;
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)] // One record of each kind.
    fn records_round_trip() {
        for message in [
            Message::HapticsQuery,
            Message::HapticsDevice {
                present: true,
                intensity: false,
            },
            Message::HapticsPlay(vec![
                Step {
                    ms: 12,
                    intensity: 0.7,
                },
                Step {
                    ms: 60,
                    intensity: 0.0,
                },
            ]),
            Message::HapticsStop,
            Message::CameraList,
            Message::Cameras(vec![Camera {
                id: "imx890".into(),
                name: "IMX890".into(),
                facing: Facing::Back,
                width: 3072,
                height: 4096,
                zoom: 1.0,
                lens: true,
            }]),
            Message::CameraConnect,
            Message::CameraSession,
            Message::CameraUnavailable("braun is not installed".into()),
            Message::CameraWatch,
            Message::TorchQuery,
            Message::TorchLight { max: 7, usual: 4 },
            Message::TorchSet { level: 4 },
            Message::TorchDone { done: true },
            Message::FingerprintQuery,
            Message::FingerprintReader {
                present: true,
                fingers: vec!["right-thumb".into(), "left-index-finger".into()],
            },
            Message::FingerprintVerify,
            Message::FingerprintCancel,
            Message::CredentialAsk {
                app: "Play Store".into(),
                title: "Confirm it's you".into(),
                description: String::new(),
                pin: true,
                fingerprint: true,
            },
            Message::CredentialSecret {
                pin: false,
                secret: b"correct horse".to_vec(),
            },
            Message::CredentialWrong { retry_ms: 30_000 },
            Message::CredentialCancelled,
            Message::CredentialOpened,
            Message::CredentialNoSheet,
            Message::CredentialClose { accepted: true },
            Message::LocationStart,
            Message::LocationStop,
            Message::LocationFix(Fix {
                latitude: 45.4642,
                longitude: 9.19,
                accuracy: 10.5,
                altitude: Some(162.0),
                speed: None,
                heading: None,
                vertical_accuracy: Some(7.0),
                speed_accuracy: Some(0.47),
                heading_accuracy: None,
                time_ms: 1_795_000_000_000,
                satellites: 11,
            }),
            Message::LocationSatellites(vec![Satellite {
                constellation: Constellation::Glonass,
                number: 18,
                band: "G1".into(),
                frequency: Some(1_600_312_500.0),
                cn0: Some(19.6),
                elevation: Some(38.5),
                azimuth: None,
                tracked: true,
                used: true,
                ephemeris: true,
                almanac: false,
            }]),
            Message::VolumeSet {
                level: 0.4,
                muted: false,
            },
            Message::VolumeState {
                level: 1.0,
                muted: true,
            },
            Message::VolumeUnavailable,
            Message::BrightnessSet {
                level: 0.25,
                window: true,
            },
            Message::BrightnessRelease,
            Message::BrightnessState { level: 0.0 },
            Message::BrightnessUnavailable,
            Message::SensorsQuery,
            Message::SensorsList(vec![Sensor {
                kind: Motion::Gyroscope,
                name: "lsm6dso_gyro".into(),
                max_range: 4.36,
                resolution: 0.000_152_716,
                min_period_us: 10_000,
            }]),
            Message::SensorsRates([10_000, 0, 50_000, 200_000, 1]),
            Message::SensorsSamples(vec![
                Sample {
                    kind: Motion::Accelerometer,
                    time_ns: 4_200_000_000,
                    value: [0.0, 9.8, -0.1],
                    accuracy: 3,
                },
                Sample {
                    kind: Motion::Magnetometer,
                    time_ns: 4_200_500_000,
                    value: [18.0, 1.5, -46.6],
                    accuracy: 1,
                },
            ]),
            Message::InfraredSend {
                carrier: 38_000,
                pattern: vec![9000, 4500, 560],
            },
            Message::InfraredSent { sent: true },
            Message::BluetoothOpen,
            Message::BluetoothReady,
            Message::BluetoothPacket {
                kind: 1,
                data: vec![0x03, 0x0c, 0x00],
            },
            Message::NfcCard,
        ]
        .into_iter()
        .chain(SCANS.map(Message::FingerprintScan))
        .chain(ENGINES.map(|engine| Message::LocationState {
            engine,
            used: 7,
            tracked: 19,
        })) {
            assert_eq!(Message::decode(&message.encode()), Ok(message));
        }
    }

    #[test]
    fn patterns_hapticd_refuses_do_not_decode() {
        let long = Message::HapticsPlay(vec![Step {
            ms: 30_001,
            intensity: 1.0,
        }]);
        assert!(Message::decode(&long.encode()).is_err());
        let silent = Message::HapticsPlay(vec![Step {
            ms: 0,
            intensity: 1.0,
        }]);
        assert!(Message::decode(&silent.encode()).is_err());
        let loud = Message::HapticsPlay(vec![Step {
            ms: 10,
            intensity: 1.5,
        }]);
        assert!(Message::decode(&loud.encode()).is_err());
    }

    #[test]
    fn positions_off_the_globe_do_not_decode() {
        let fix = Fix {
            latitude: 91.0,
            longitude: 0.0,
            accuracy: 5.0,
            altitude: None,
            speed: None,
            heading: None,
            vertical_accuracy: None,
            speed_accuracy: None,
            heading_accuracy: None,
            time_ms: 0,
            satellites: 0,
        };
        assert!(Message::decode(&Message::LocationFix(fix).encode()).is_err());
        let infinite = Fix {
            latitude: 0.0,
            altitude: Some(f64::INFINITY),
            ..fix
        };
        assert!(Message::decode(&Message::LocationFix(infinite).encode()).is_err());
    }

    #[test]
    fn levels_outside_their_range_do_not_decode() {
        for level in [-0.1, 1.5, f32::NAN] {
            let set = Message::BrightnessSet {
                level,
                window: false,
            };
            assert!(Message::decode(&set.encode()).is_err());
        }
    }

    #[test]
    fn readings_android_cannot_take_do_not_decode() {
        let sample = |value, accuracy| {
            Message::SensorsSamples(vec![Sample {
                kind: Motion::Accelerometer,
                time_ns: 1,
                value,
                accuracy,
            }])
            .encode()
        };
        assert!(Message::decode(&sample([0.0; 3], 3)).is_ok());
        assert!(Message::decode(&sample([0.0; 3], 4)).is_err());
        assert!(Message::decode(&sample([0.0, f32::NAN, 0.0], 3)).is_err());
    }

    #[test]
    fn a_card_that_came_is_all_its_record_can_say() {
        let mut record = Message::NfcCard.encode();
        // As the NFC HAL has it.
        assert_eq!(record, *b"DLDEV001\xa0\0\0\0");
        record.push(0);
        assert!(Message::decode(&record).is_err());
    }

    #[test]
    fn other_records_are_refused() {
        assert!(Message::decode(b"DLAUD001\x01\0\0\0").is_err());
        let mut trailing = Message::HapticsStop.encode();
        trailing.push(0);
        assert!(Message::decode(&trailing).is_err());
    }
}
