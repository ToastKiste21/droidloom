//! Android's Bluetooth on the host's.
//!
//! The adapter stays BlueZ's, with the host's headset on it. Android's
//! Bluetooth stack talks HCI to a controller that exists only here: a search
//! for low-energy devices becomes one of BlueZ's ([`bluez`]), a connection
//! one that BlueZ makes, and what Android then asks of the device over ATT is
//! answered from the services BlueZ read ([`gatt`]).
//!
//! That is what apps for watches, trackers and beacons need. The rest a
//! controller could do finds nothing: there is no classic Bluetooth, so no
//! sound over Android, no advertising, and no pairing by Android; a device
//! that needs a pairing is paired in the host's settings. A device that plays
//! the host's sound is not connected for Android.

mod bluez;
mod gatt;

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{MAX_RECORD, Message};
use futures_lite::future;

use bluez::{Address, Bluez, Seen, Values};
use gatt::Server;

const COMMAND: u8 = 1;
const ACL: u8 = 2;
const EVENT: u8 = 4;

/// The address Android takes for its own: a local one, the same on every
/// phone, since nothing of it reaches the air.
const OWN_ADDRESS: Address = [0x01, 0x54, 0x42, 0x4c, 0x44, 0x02];
/// Bytes of one ACL packet's data and how many Android may have under way.
const ACL_LENGTH: u16 = 251;
const ACL_PACKETS: u8 = 12;
/// How many devices Android may be connected to.
const MAX_LINKS: usize = 7;
/// How many addresses the filter accept list takes.
const ACCEPT_LIST: usize = 32;
/// How long BlueZ may read a device's services.
const RESOLVE: Duration = Duration::from_secs(25);
/// Pause between two attempts to connect.
const RETRY: Duration = Duration::from_secs(1);
/// How long a device that is wanted but not there is searched without a
/// pause, and for how long of every round after that: an app may want its
/// watch back for hours, and a search costs the battery and shares the radio
/// with the host's headset.
const EAGER: Duration = Duration::from_secs(30);
const LISTEN: Duration = Duration::from_secs(6);
const ROUND: Duration = Duration::from_secs(60);

const SUCCESS: u8 = 0x00;
const UNKNOWN_COMMAND: u8 = 0x01;
const UNKNOWN_CONNECTION: u8 = 0x02;
const PAGE_TIMEOUT: u8 = 0x04;
const COMMAND_DISALLOWED: u8 = 0x0c;
const UNSUPPORTED: u8 = 0x11;
const INVALID_PARAMETERS: u8 = 0x12;
const REMOTE_ENDED: u8 = 0x13;
const LOCAL_ENDED: u8 = 0x16;

const ATT: u16 = 4;
const SIGNALS: u16 = 5;
const SECURITY: u16 = 6;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]))
}

/// Android's end.
#[derive(Clone)]
struct Android(Arc<SeqPacket>);

impl Android {
    fn packet(&self, kind: u8, data: Vec<u8>) {
        // A stack that left shows in the reader.
        let _ = self
            .0
            .send_record(&Message::BluetoothPacket { kind, data }.encode(), &[]);
    }

    fn event(&self, code: u8, parameters: &[u8]) {
        let length = u8::try_from(parameters.len()).unwrap_or(u8::MAX);
        let parameters = &parameters[..usize::from(length)];
        self.packet(EVENT, [&[code, length], parameters].concat());
    }

    fn complete(&self, command: u16, results: &[u8]) {
        let [low, high] = command.to_le_bytes();
        self.event(0x0e, &[&[1, low, high], results].concat());
    }

    fn status(&self, command: u16, status: u8) {
        let [low, high] = command.to_le_bytes();
        self.event(0x0f, &[status, 1, low, high]);
    }

    fn low_energy(&self, subevent: u8, parameters: &[u8]) {
        self.event(0x3e, &[&[subevent], parameters].concat());
    }

    /// One L2CAP PDU, in as many ACL packets as it takes.
    fn send(&self, link: u16, channel: u16, payload: &[u8]) {
        let length = u16::try_from(payload.len()).unwrap_or(u16::MAX);
        let pdu = [&length.to_le_bytes()[..], &channel.to_le_bytes(), payload].concat();
        for (index, part) in pdu.chunks(usize::from(ACL_LENGTH)).enumerate() {
            // The first of a PDU, or going on.
            let head = link | if index == 0 { 0x2000 } else { 0x1000 };
            let length = u16::try_from(part.len()).unwrap_or(0);
            self.packet(
                ACL,
                [&head.to_le_bytes()[..], &length.to_le_bytes(), part].concat(),
            );
        }
    }

    /// A device heard, as legacy advertising reports.
    fn heard(&self, seen: &Seen) {
        let strength = seen.rssi.unwrap_or(127).to_le_bytes();
        let [first, second] = seen.advertisement();
        // Connectable and scannable; then its scan response.
        for (kind, data) in [(0u8, first), (4, second)] {
            let length = u8::try_from(data.len()).unwrap_or(0);
            self.low_energy(
                0x02,
                &[
                    &[1, kind, u8::from(seen.random)][..],
                    &seen.address,
                    &[length],
                    &data,
                    &strength,
                ]
                .concat(),
            );
        }
    }
}

/// A search that ends with this.
struct Search {
    _cancel: async_channel::Sender<()>,
}

impl Search {
    /// Tells `report` every device heard, also over a BlueZ that restarts.
    fn start(mut report: impl FnMut(&Seen) + Send + 'static) -> io::Result<Self> {
        let (cancel, cancelled) = async_channel::bounded(1);
        thread::Builder::new()
            .name("bt-search".into())
            .spawn(move || {
                let mut said = false;
                while !cancelled.is_closed() {
                    match future::block_on(bluez::search(&cancelled, &mut report)) {
                        Ok(()) if cancelled.is_closed() => {}
                        Ok(()) => thread::sleep(RETRY),
                        Err(error) => {
                            if !said {
                                eprintln!("droidloom-devices: no Bluetooth search: {error}");
                            }
                            said = true;
                            thread::sleep(RETRY);
                        }
                    }
                }
            })?;
        Ok(Self { _cancel: cancel })
    }
}

/// A device connected for Android.
struct Link {
    address: Address,
    /// Requests for the device, answered in their order.
    requests: mpsc::Sender<Vec<u8>>,
    /// An L2CAP PDU under way.
    pdu: Vec<u8>,
    /// Ends the watch on the device.
    _watch: async_channel::Sender<()>,
    path: String,
    /// The host had it connected before Android, and keeps it.
    kept: bool,
}

/// What a connection attempt and the controller share.
#[derive(Default)]
struct Links {
    links: Mutex<HashMap<u16, Link>>,
    next: AtomicU16,
    /// Devices BlueZ connected for Android, by their path. BlueZ connects one
    /// again by itself once a value of it was followed: that is Android's
    /// still, not the host's.
    ours: Mutex<HashSet<String>>,
    /// Devices BlueZ is disconnecting; nobody connects them meanwhile.
    leaving: Mutex<HashSet<String>>,
}

impl Links {
    /// Disconnects a device that was connected for Android, which also ends
    /// BlueZ's own attempts to get it back.
    fn leave(&self, bluez: &Bluez, path: &str) {
        bluez.disconnect_device(path);
        lock(&self.ours).remove(path);
        lock(&self.leaving).remove(path);
    }
}

/// Android's wish to be connected to one of some devices.
struct Attempt {
    cancelled: Arc<AtomicBool>,
}

struct Controller {
    android: Android,
    bluez: Bluez,
    links: Arc<Links>,
    accepted: Vec<(u8, Address)>,
    search: Option<Search>,
    attempt: Option<Attempt>,
    /// Counts the inquiries, so that one cancelled does not report its end.
    inquiry: Arc<AtomicU16>,
}

/// Commands the stack may send that a controller without a radio has nothing
/// to do for.
const NOTHING_TO_DO: [u16; 34] = [
    0x0404, 0x080f, 0x0c01, 0x0c05, 0x0c13, 0x0c16, 0x0c18, 0x0c1a, 0x0c1c, 0x0c1e, 0x0c20, 0x0c24,
    0x0c26, 0x0c28, 0x0c31, 0x0c33, 0x0c3a, 0x0c43, 0x0c45, 0x0c47, 0x0c52, 0x0c56, 0x0c5b, 0x0c63,
    0x0c6d, 0x0c7a, 0x2001, 0x2005, 0x2006, 0x2008, 0x2009, 0x200b, 0x2024, 0x2031,
];

/// Octet and bit of commands in Read Local Supported Commands, for those
/// handled here.
const SUPPORTED: [(usize, u8); 75] = [
    (0, 0),
    (0, 1),
    (0, 3),
    (0, 5),
    (0, 7),
    (2, 3),
    (2, 4),
    (2, 7),
    (5, 4),
    (5, 6),
    (5, 7),
    (6, 0),
    (6, 5),
    (6, 7),
    (7, 0),
    (7, 1),
    (7, 3),
    (7, 5),
    (7, 7),
    (8, 1),
    (8, 3),
    (8, 5),
    (9, 0),
    (9, 1),
    (9, 2),
    (9, 3),
    (9, 5),
    (10, 2),
    (10, 5),
    (10, 6),
    (11, 4),
    (12, 5),
    (12, 7),
    (13, 1),
    (14, 3),
    (14, 5),
    (14, 6),
    (14, 7),
    (15, 1),
    (15, 5),
    (17, 1),
    (17, 6),
    (18, 0),
    (18, 3),
    (20, 4),
    (22, 2),
    (24, 6),
    (25, 0),
    (25, 1),
    (25, 2),
    (25, 4),
    (25, 5),
    (25, 6),
    (25, 7),
    (26, 0),
    (26, 2),
    (26, 3),
    (26, 4),
    (26, 5),
    (26, 6),
    (26, 7),
    (27, 0),
    (27, 1),
    (27, 2),
    (27, 5),
    (27, 7),
    (28, 3),
    (32, 3),
    (33, 6),
    (33, 7),
    (34, 0),
    (35, 3),
    (35, 4),
    (35, 5),
    (35, 6),
];

impl Controller {
    fn new(android: Android, bluez: Bluez) -> Self {
        let links = Links::default();
        links.next.store(0x40, Ordering::Relaxed);
        Self {
            android,
            bluez,
            links: Arc::new(links),
            accepted: Vec::new(),
            search: None,
            attempt: None,
            inquiry: Arc::default(),
        }
    }

    fn reset(&mut self) {
        self.search = None;
        self.cancel_attempt();
        self.accepted.clear();
        self.inquiry.fetch_add(1, Ordering::Relaxed);
        let links: Vec<Link> = lock(&self.links.links)
            .drain()
            .map(|(_, link)| link)
            .collect();
        for link in links {
            self.let_go(link);
        }
    }

    fn cancel_attempt(&mut self) -> bool {
        let Some(attempt) = self.attempt.take() else {
            return false;
        };
        // Whoever sets it first has the word: the attempt that got through,
        // or this.
        !attempt.cancelled.swap(true, Ordering::AcqRel)
    }

    /// Disconnects a device that was connected for Android only.
    fn let_go(&self, link: Link) {
        if link.kept {
            return;
        }
        lock(&self.links.leaving).insert(link.path.clone());
        let (bluez, links) = (self.bluez.clone(), Arc::clone(&self.links));
        thread::spawn(move || links.leave(&bluez, &link.path));
    }

    fn command(&mut self, packet: &[u8]) {
        let Some((command, parameters)) = word(packet, 0).zip(packet.get(3..)) else {
            return;
        };
        let android = &self.android;
        match command {
            // Reset.
            0x0c03 => {
                self.reset();
                self.android.complete(command, &[SUCCESS]);
            }
            // Inquiry: nothing is found, once its time is over.
            0x0401 => {
                android.status(command, SUCCESS);
                let units = u32::from(parameters.get(3).copied().unwrap_or(0).max(1));
                let round = self.inquiry.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                let (inquiry, android) = (Arc::clone(&self.inquiry), android.clone());
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(1280) * units);
                    if inquiry.load(Ordering::Relaxed) == round {
                        android.event(0x01, &[SUCCESS]);
                    }
                });
            }
            0x0402 => {
                self.inquiry.fetch_add(1, Ordering::Relaxed);
                android.complete(command, &[SUCCESS]);
            }
            // Classic connections go nowhere.
            0x0405 => {
                android.status(command, SUCCESS);
                let address = parameters.get(..6).unwrap_or(&[0; 6]);
                android.event(0x03, &[&[PAGE_TIMEOUT, 0, 0], address, &[1, 0]].concat());
            }
            0x0408 | 0x041a => {
                let address = parameters.get(..6).unwrap_or(&[0; 6]);
                android.complete(command, &[&[UNKNOWN_CONNECTION], address].concat());
            }
            // The name of a device, if the host knows it.
            0x0419 => {
                android.status(command, SUCCESS);
                let address: Address = parameters
                    .get(..6)
                    .and_then(|bytes| bytes.try_into().ok())
                    .unwrap_or_default();
                let (bluez, android) = (self.bluez.clone(), android.clone());
                thread::spawn(move || {
                    let name = bluez.name(&address);
                    let mut field = name.clone().unwrap_or_default().into_bytes();
                    field.resize(248, 0);
                    let status = if name.is_some() {
                        SUCCESS
                    } else {
                        PAGE_TIMEOUT
                    };
                    android.event(0x07, &[&[status][..], &address, &field].concat());
                });
            }
            // Disconnect.
            0x0406 => {
                let handle = word(parameters, 0).unwrap_or(0);
                let link = lock(&self.links.links).remove(&handle);
                android.status(
                    command,
                    if link.is_some() {
                        SUCCESS
                    } else {
                        UNKNOWN_CONNECTION
                    },
                );
                if let Some(link) = link {
                    let [low, high] = handle.to_le_bytes();
                    android.event(0x05, &[SUCCESS, low, high, LOCAL_ENDED]);
                    self.let_go(link);
                }
            }
            // The other side's version: Bluetooth 5.0, of nobody.
            0x041d => {
                let [low, high] = word(parameters, 0).unwrap_or(0).to_le_bytes();
                android.status(command, SUCCESS);
                android.event(0x0c, &[SUCCESS, low, high, 9, 0xff, 0xff, 0, 0]);
            }
            0x0c12 => android.complete(command, &[SUCCESS, 0, 0]),
            0x0c0d => android.complete(command, &[SUCCESS, 0, 0, 0, 0]),
            0x0c14 => android.complete(command, &[&[SUCCESS][..], &[0; 248]].concat()),
            0x0c23 => android.complete(command, &[SUCCESS, 0, 0, 0]),
            0x0c25 => android.complete(command, &[SUCCESS, 0x60, 0]),
            0x0c2d => {
                let [low, high] = word(parameters, 0).unwrap_or(0).to_le_bytes();
                android.complete(command, &[SUCCESS, low, high, 0]);
            }
            0x0c58 => android.complete(command, &[SUCCESS, 0]),
            // Bluetooth 5.0, of nobody.
            0x1001 => android.complete(command, &[SUCCESS, 9, 0, 0, 9, 0xff, 0xff, 0, 0]),
            0x1002 => {
                let mut commands = [0u8; 64];
                for (octet, bit) in SUPPORTED {
                    commands[octet] |= 1 << bit;
                }
                android.complete(command, &[&[SUCCESS][..], &commands].concat());
            }
            0x1003 => android.complete(command, &[&[SUCCESS][..], &features(0)].concat()),
            0x1004 => {
                let page = parameters.first().copied().unwrap_or(0);
                android.complete(
                    command,
                    &[&[SUCCESS, page, 1][..], &features(page)].concat(),
                );
            }
            // Classic buffers, which nothing uses: 1021 bytes, 8 packets.
            0x1005 => android.complete(command, &[SUCCESS, 0xfd, 0x03, 0, 8, 0, 0, 0]),
            0x1009 => android.complete(command, &[&[SUCCESS][..], &OWN_ADDRESS].concat()),
            // Signal strength of a link: none is known.
            0x1405 => {
                let [low, high] = word(parameters, 0).unwrap_or(0).to_le_bytes();
                android.complete(command, &[SUCCESS, low, high, 127]);
            }
            0x1408 => {
                let [low, high] = word(parameters, 0).unwrap_or(0).to_le_bytes();
                android.complete(command, &[SUCCESS, low, high, 16]);
            }
            0x2002 => {
                let [low, high] = ACL_LENGTH.to_le_bytes();
                android.complete(command, &[SUCCESS, low, high, ACL_PACKETS]);
            }
            // Encryption, which the host does, and longer packets.
            0x2003 => android.complete(command, &[SUCCESS, 0x21, 0, 0, 0, 0, 0, 0, 0]),
            0x2007 => android.complete(command, &[SUCCESS, 0]),
            // Advertising: refused, not pretended.
            0x200a => {
                let on = parameters.first() == Some(&1);
                android.complete(command, &[if on { COMMAND_DISALLOWED } else { SUCCESS }]);
            }
            0x200c => {
                let on = parameters.first() == Some(&1);
                self.scan(on);
                self.android.complete(command, &[SUCCESS]);
            }
            0x200d => self.connect(command, parameters),
            0x200e => {
                let was = self.cancel_attempt();
                self.android
                    .complete(command, &[if was { SUCCESS } else { COMMAND_DISALLOWED }]);
                if was {
                    self.android.connected(UNKNOWN_CONNECTION, 0, (0, [0; 6]));
                }
            }
            // The filter accept list.
            0x200f => android.complete(command, &[SUCCESS, ACCEPT_LIST as u8]),
            0x2010 => {
                self.accepted.clear();
                self.android.complete(command, &[SUCCESS]);
            }
            0x2011 | 0x2012 => {
                let entry = parameters
                    .split_first()
                    .and_then(|(kind, address)| Some((*kind, address.try_into().ok()?)));
                let status = match entry {
                    None => INVALID_PARAMETERS,
                    Some(entry) => {
                        self.accepted.retain(|known| *known != entry);
                        if command == 0x2011 && self.accepted.len() >= ACCEPT_LIST {
                            // Memory capacity exceeded.
                            0x07
                        } else {
                            if command == 0x2011 {
                                self.accepted.push(entry);
                            }
                            SUCCESS
                        }
                    }
                };
                self.android.complete(command, &[status]);
            }
            // Connection update: BlueZ and the device settle it; Android gets
            // what it asked for.
            0x2013 => {
                android.status(command, SUCCESS);
                if let (Some(handle), Some(interval)) = (parameters.get(..2), parameters.get(4..10))
                {
                    android.low_energy(0x03, &[&[SUCCESS][..], handle, interval].concat());
                }
            }
            0x2016 => {
                let [low, high] = word(parameters, 0).unwrap_or(0).to_le_bytes();
                android.status(command, SUCCESS);
                android.low_energy(0x04, &[SUCCESS, low, high, 0x20, 0, 0, 0, 0, 0, 0, 0]);
            }
            0x2018 => {
                let random = random();
                android.complete(command, &[&[SUCCESS][..], &random].concat());
            }
            // No key exists to start encryption with.
            0x2019 => android.status(command, UNSUPPORTED),
            // Searching, connecting and being the central, also together.
            0x201c => {
                android.complete(command, &[SUCCESS, 0x70, 0, 0xc0, 0x13, 0, 0, 0, 0]);
            }
            0x2022 => {
                let [low, high] = word(parameters, 0).unwrap_or(0).to_le_bytes();
                android.complete(command, &[SUCCESS, low, high]);
            }
            0x2023 => android.complete(command, &[SUCCESS, 27, 0, 0x48, 0x01]),
            0x202f => android.complete(command, &[SUCCESS, 251, 0, 0x48, 0x08, 251, 0, 0x48, 0x08]),
            0x2030 => {
                let [low, high] = word(parameters, 0).unwrap_or(0).to_le_bytes();
                android.complete(command, &[SUCCESS, low, high, 1, 1]);
            }
            0x2032 => {
                let [low, high] = word(parameters, 0).unwrap_or(0).to_le_bytes();
                android.status(command, SUCCESS);
                android.low_energy(0x0c, &[SUCCESS, low, high, 1, 1]);
            }
            _ if NOTHING_TO_DO.contains(&command) => android.complete(command, &[SUCCESS]),
            // Those answered by a status, not a completion.
            0x0407..=0x0420 | 0x0801..=0x080b | 0x2043 | 0x2060 => {
                android.status(command, UNKNOWN_COMMAND)
            }
            _ => android.complete(command, &[UNKNOWN_COMMAND]),
        }
    }

    fn scan(&mut self, on: bool) {
        if !on {
            self.search = None;
        } else if self.search.is_none() {
            let android = self.android.clone();
            match Search::start(move |seen| android.heard(seen)) {
                Ok(search) => self.search = Some(search),
                Err(error) => eprintln!("droidloom-devices: no Bluetooth search: {error}"),
            }
        }
    }

    /// LE Create Connection.
    fn connect(&mut self, command: u16, parameters: &[u8]) {
        let filtered = parameters.get(4) == Some(&1);
        let peer = parameters
            .get(5)
            .zip(parameters.get(6..12))
            .and_then(|(kind, address)| Some((*kind, Address::try_from(address).ok()?)));
        let peers = match (filtered, peer) {
            (true, _) => self.accepted.clone(),
            (false, Some(peer)) => vec![peer],
            (false, None) => {
                self.android.status(command, INVALID_PARAMETERS);
                return;
            }
        };
        let running = self
            .attempt
            .as_ref()
            .is_some_and(|attempt| !attempt.cancelled.load(Ordering::Acquire));
        if running || peers.is_empty() || lock(&self.links.links).len() >= MAX_LINKS {
            self.android.status(command, COMMAND_DISALLOWED);
            return;
        }
        self.android.status(command, SUCCESS);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.attempt = Some(Attempt {
            cancelled: Arc::clone(&cancelled),
        });
        let (android, bluez, links) = (
            self.android.clone(),
            self.bluez.clone(),
            Arc::clone(&self.links),
        );
        thread::spawn(move || attempt(&android, &bluez, &links, &peers, &cancelled));
    }

    /// An ACL packet of Android's.
    fn data(&mut self, packet: &[u8]) {
        let Some(head) = word(packet, 0) else { return };
        let handle = head & 0x0fff;
        let [low, high] = handle.to_le_bytes();
        // The controller's buffer is free again at once.
        self.android.event(0x13, &[1, low, high, 1, 0]);
        let payload = packet.get(4..).unwrap_or_default();
        let mut links = lock(&self.links.links);
        let Some(link) = links.get_mut(&handle) else {
            return;
        };
        if head & 0x3000 != 0x1000 {
            link.pdu.clear();
        }
        link.pdu.extend_from_slice(payload);
        let (Some(length), Some(channel)) = (word(&link.pdu, 0), word(&link.pdu, 2)) else {
            return;
        };
        if link.pdu.len() < usize::from(length) + 4 {
            return;
        }
        let pdu = std::mem::take(&mut link.pdu)[4..].to_vec();
        match channel {
            ATT => {
                let _ = link.requests.send(pdu);
            }
            SIGNALS => {
                if let Some(answer) = signal(&pdu) {
                    self.android.send(handle, SIGNALS, &answer);
                }
            }
            // Pairing: not supported. The host pairs.
            SECURITY if pdu.first() == Some(&0x01) => {
                self.android.send(handle, SECURITY, &[0x05, 0x05])
            }
            _ => {}
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.reset();
    }
}

impl Android {
    /// LE Connection Complete: central, 30 ms, no latency, 5 s.
    fn connected(&self, status: u8, handle: u16, (kind, address): (u8, Address)) {
        let [low, high] = handle.to_le_bytes();
        self.low_energy(
            0x01,
            &[
                &[status, low, high, 0, kind][..],
                &address,
                &[24, 0, 0, 0, 0xf4, 0x01, 0],
            ]
            .concat(),
        );
    }
}

/// The features Android sees: a page of eight bytes.
fn features(page: u8) -> [u8; 8] {
    match page {
        // Signal strength in inquiry results, low energy, extended inquiry
        // results, simple pairing, and that there are more pages.
        0 => [0, 0, 0, 0x40, 0x40, 0, 0x08 | 0x01, 0x80],
        // The host side of simple pairing and low energy.
        1 => [0x03, 0, 0, 0, 0, 0, 0, 0],
        _ => [0; 8],
    }
}

fn random() -> [u8; 8] {
    let mut bytes = [0u8; 8];
    // SAFETY: the buffer is writable for its length. Eight bytes come whole.
    let got = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    debug_assert_eq!(got, 8);
    bytes
}

/// The answer to an L2CAP signal: nothing but fixed channels exists here.
fn signal(pdu: &[u8]) -> Option<Vec<u8>> {
    let (code, id) = (*pdu.first()?, *pdu.get(1)?);
    match code {
        // LE credit based connection: no such service.
        0x14 => Some([&[0x15, id, 10, 0][..], &[0; 8], &[2, 0]].concat()),
        // Answers and rejects need none.
        0x01 | 0x13 | 0x15 | 0x18 | 0x1a => None,
        _ => Some(vec![0x01, id, 2, 0, 0, 0]),
    }
}

/// Whether a device that is not there is searched `waited` after it was
/// wanted.
fn searching(waited: Duration) -> bool {
    waited < EAGER || waited.as_secs() % ROUND.as_secs() < LISTEN.as_secs()
}

/// Connects to the first of `peers` that can be had, until cancelled.
fn attempt(
    android: &Android,
    bluez: &Bluez,
    links: &Arc<Links>,
    peers: &[(u8, Address)],
    cancelled: &Arc<AtomicBool>,
) {
    let wanted = Instant::now();
    let mut search = None;
    let mut said = false;
    while !cancelled.load(Ordering::Acquire) {
        let mut unknown = false;
        for peer in peers {
            if lock(&links.links)
                .values()
                .any(|link| link.address == peer.1)
            {
                continue;
            }
            let Some(device) = bluez.device(&peer.1) else {
                unknown = true;
                continue;
            };
            if device.audio {
                if !said {
                    eprintln!(
                        "droidloom-devices: an audio device stays the host's; Android does not get it"
                    );
                }
                said = true;
                continue;
            }
            if lock(&links.leaving).contains(&device.path) {
                continue;
            }
            let kept = device.connected && !lock(&links.ours).contains(&device.path);
            if !kept {
                lock(&links.ours).insert(device.path.clone());
            }
            if !device.connected
                && let Err(error) = bluez.connect_device(&device.path)
            {
                if !said {
                    eprintln!("droidloom-devices: a Bluetooth device did not connect: {error}");
                }
                said = true;
                // Whoever connects it before the next try owns it.
                lock(&links.ours).remove(&device.path);
                continue;
            }
            let deadline = Instant::now() + RESOLVE;
            while !bluez.is_resolved(&device.path)
                && Instant::now() < deadline
                && !cancelled.load(Ordering::Acquire)
                && bluez.is_connected(&device.path)
            {
                thread::sleep(Duration::from_millis(100));
            }
            let services = bluez
                .is_resolved(&device.path)
                .then(|| bluez.services(&device.path).ok())
                .flatten();
            let taken = services.is_some() && !cancelled.swap(true, Ordering::AcqRel);
            match services {
                Some((services, mtu)) if taken => {
                    let server = Server::new(services, mtu);
                    open(android, bluez, links, *peer, &device.path, kept, server);
                    return;
                }
                _ => {
                    if !kept {
                        links.leave(bluez, &device.path);
                    }
                }
            }
            if cancelled.load(Ordering::Acquire) {
                return;
            }
        }
        // BlueZ connects only to what it has seen.
        if !unknown || !searching(wanted.elapsed()) {
            search = None;
        } else if search.is_none() {
            search = Search::start(|_| {}).ok();
        }
        thread::sleep(RETRY);
    }
}

/// Makes a connected device one of Android's links.
fn open(
    android: &Android,
    bluez: &Bluez,
    links: &Arc<Links>,
    peer: (u8, Address),
    path: &str,
    kept: bool,
    mut server: Server,
) {
    let handle = {
        let mut open = lock(&links.links);
        let handle = loop {
            // Handles go up to 0x0eff.
            let next = 0x40 + links.next.fetch_add(1, Ordering::Relaxed) % 0x0e00;
            if !open.contains_key(&next) {
                break next;
            }
        };
        let (requests, queue) = mpsc::channel::<Vec<u8>>();
        let (watch, watched) = async_channel::bounded(1);
        open.insert(
            handle,
            Link {
                address: peer.1,
                requests,
                pdu: Vec::new(),
                _watch: watch,
                path: path.to_owned(),
                kept,
            },
        );
        let answers = android.clone();
        let follow = {
            let android = android.clone();
            move |value: u16, socket: OwnedFd| follow(&android, handle, value, socket)
        };
        let mut values = Values {
            bluez: bluez.clone(),
            device: path.to_owned(),
            follow,
            following: HashMap::new(),
        };
        // Ends when the link, and with it the sender, is dropped.
        thread::spawn(move || {
            for request in queue {
                if let Some(answer) = server.answer(&request, &mut values) {
                    answers.send(handle, ATT, &answer);
                }
            }
        });
        let (gone, bluez) = (android.clone(), bluez.clone());
        let (all, path) = (Arc::clone(links), path.to_owned());
        thread::spawn(move || {
            // Without a bus the device is lost as well.
            if future::block_on(bluez::gone(&path, &watched)).unwrap_or(true)
                && lock(&all.links).remove(&handle).is_some()
            {
                if !kept {
                    all.leave(&bluez, &path);
                }
                let [low, high] = handle.to_le_bytes();
                gone.event(0x05, &[SUCCESS, low, high, REMOTE_ENDED]);
            }
        });
        // Told with the list still locked: no data or end of this link can
        // overtake it.
        android.connected(SUCCESS, handle, peer);
        handle
    };
    debug_assert!(handle >= 0x40);
}

/// Sends the changes that come over `socket` as the value `value`'s.
fn follow(android: &Android, link: u16, value: u16, socket: OwnedFd) {
    let android = android.clone();
    thread::spawn(move || {
        let mut bytes = [0u8; 520];
        loop {
            // BlueZ's sockets do not block.
            let mut ready = libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd of this frame; the descriptor is open while
            // this thread owns it.
            unsafe { libc::poll(&raw mut ready, 1, -1) };
            // SAFETY: the buffer is writable for its length.
            let got = unsafe {
                libc::recv(
                    socket.as_raw_fd(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            match usize::try_from(got) {
                Ok(0) => return,
                Ok(length) => {
                    let [low, high] = value.to_le_bytes();
                    android.send(
                        link,
                        ATT,
                        &[&[0x1b, low, high][..], &bytes[..length]].concat(),
                    );
                }
                Err(_)
                    if matches!(
                        io::Error::last_os_error().kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => return,
            }
        }
    });
}

/// Serves Android's Bluetooth stack until it closes the connection.
pub fn serve(socket: &Arc<SeqPacket>) -> io::Result<()> {
    let mut bytes = vec![0; MAX_RECORD];
    let mut controller: Option<Controller> = None;
    loop {
        let record = match socket.receive_record_into(&mut bytes) {
            Ok(record) => record,
            Err(IpcError::PeerClosed) => return Ok(()),
            Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io::Error::other(error)),
        };
        match (
            Message::decode(record.bytes).map_err(io::Error::other)?,
            &mut controller,
        ) {
            (Message::BluetoothOpen, None) => {
                let bluez = Bluez::connect().map_err(io::Error::other)?;
                controller = Some(Controller::new(Android(Arc::clone(socket)), bluez));
                socket
                    .send_record(&Message::BluetoothReady.encode(), &[])
                    .map_err(io::Error::other)?;
            }
            (
                Message::BluetoothPacket {
                    kind: COMMAND,
                    data,
                },
                Some(controller),
            ) => controller.command(&data),
            (Message::BluetoothPacket { kind: ACL, data }, Some(controller)) => {
                controller.data(&data)
            }
            // Sound and isochronous data: no such link exists.
            (Message::BluetoothPacket { .. }, Some(_)) => {}
            _ => return Err(io::Error::other("record for another endpoint")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_that_stays_away_is_searched_seldom() {
        let at = |seconds| searching(Duration::from_secs(seconds));
        assert!(at(0) && at(29) && !at(30) && !at(59));
        assert!(at(60) && at(65) && !at(66) && !at(119) && at(3600));
        let hour = (3600..7200).filter(|second| at(*second)).count();
        assert_eq!(hour, 360);
    }
}
