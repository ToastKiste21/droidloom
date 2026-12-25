//! The host's Bluetooth through BlueZ: finding low-energy devices, connecting
//! them, and their GATT values.
//!
//! BlueZ keeps the adapter and every link, so the host's headset stays
//! connected beside this. A search here is one more discovery session of
//! BlueZ's, and it ends with the bus connection that asked for it.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::time::Duration;

use futures_lite::{StreamExt, future};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{MatchRule, MessageStream, message::Type};

use super::gatt::{Characteristic, Descriptor, Io, Place, Service, Uuid, error, properties};

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const BATTERY: &str = "org.bluez.Battery1";
const CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECTS: &str = "org.freedesktop.DBus.ObjectManager";
/// A connection attempt of BlueZ's ends by itself before this.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Audio profiles: a device with one of them is the host's to connect, since
/// BlueZ would bring up its sound too.
const AUDIO: [&str; 5] = [
    "0000110b-",
    "0000110a-",
    "0000111e-",
    "00001108-",
    "0000110d-",
];

/// An object's interfaces and their properties.
pub type Interfaces = HashMap<String, HashMap<String, OwnedValue>>;
type Objects = HashMap<OwnedObjectPath, Interfaces>;

/// A device address as HCI has it: least significant byte first.
pub type Address = [u8; 6];

fn address(text: &str) -> Option<Address> {
    let mut bytes = [0; 6];
    let mut parts = text.split(':');
    for byte in bytes.iter_mut().rev() {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(bytes)
}

fn get<'a, T: TryFrom<&'a Value<'a>>>(
    properties: &'a HashMap<String, OwnedValue>,
    name: &str,
) -> Option<T> {
    properties
        .get(name)
        .and_then(|value| T::try_from(value).ok())
}

fn strings(properties: &HashMap<String, OwnedValue>, name: &str) -> Vec<String> {
    properties
        .get(name)
        .and_then(|value| Vec::<String>::try_from(value.try_clone().ok()?).ok())
        .unwrap_or_default()
}

/// What a device says of itself, from BlueZ's properties.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    pub address: Address,
    pub random: bool,
    pub rssi: Option<i8>,
    name: Option<String>,
    uuids: Vec<Uuid>,
    manufacturer: Vec<(u16, Vec<u8>)>,
    service_data: Vec<(Uuid, Vec<u8>)>,
    power: Option<i8>,
    appearance: Option<u16>,
    flags: Option<u8>,
}

fn small(value: i16) -> i8 {
    i8::try_from(value.clamp(-127, 20)).unwrap_or(127)
}

impl Seen {
    /// Takes the properties of a `Device1` in. True if they are news from the
    /// air: a signal strength or what was advertised.
    pub fn update(&mut self, changed: &HashMap<String, OwnedValue>) -> bool {
        let mut news = false;
        for (name, value) in changed {
            match name.as_str() {
                "Address" => {
                    if let Some(address) = <&str>::try_from(value).ok().and_then(address) {
                        self.address = address;
                    }
                }
                "AddressType" => self.random = <&str>::try_from(value).is_ok_and(|t| t == "random"),
                "RSSI" => {
                    self.rssi = i16::try_from(value).ok().map(small);
                    news = true;
                }
                "TxPower" => self.power = i16::try_from(value).ok().map(small),
                "Appearance" => self.appearance = u16::try_from(value).ok(),
                "Name" => self.name = <&str>::try_from(value).ok().map(str::to_owned),
                "UUIDs" => {
                    self.uuids = strings(changed, name)
                        .iter()
                        .filter_map(|uuid| Uuid::parse(uuid))
                        .collect();
                }
                "AdvertisingFlags" => {
                    self.flags = value
                        .try_clone()
                        .ok()
                        .and_then(|value| Vec::<u8>::try_from(value).ok())
                        .and_then(|flags| flags.first().copied());
                }
                "ManufacturerData" => {
                    self.manufacturer = value
                        .try_clone()
                        .ok()
                        .and_then(|value| HashMap::<u16, OwnedValue>::try_from(value).ok())
                        .into_iter()
                        .flatten()
                        .filter_map(|(company, data)| {
                            Some((company, Vec::<u8>::try_from(data).ok()?))
                        })
                        .collect();
                    self.manufacturer.sort();
                    news = true;
                }
                "ServiceData" => {
                    self.service_data = value
                        .try_clone()
                        .ok()
                        .and_then(|value| HashMap::<String, OwnedValue>::try_from(value).ok())
                        .into_iter()
                        .flatten()
                        .filter_map(|(uuid, data)| {
                            Some((Uuid::parse(&uuid)?, Vec::<u8>::try_from(data).ok()?))
                        })
                        .collect();
                    self.service_data.sort_by_key(|(uuid, _)| uuid.0);
                    news = true;
                }
                _ => {}
            }
        }
        news
    }

    /// An advertisement and a scan response of at most 31 bytes each that say
    /// the same: BlueZ has taken the original ones apart.
    pub fn advertisement(&self) -> [Vec<u8>; 2] {
        let mut fields: Vec<Vec<u8>> = Vec::new();
        let mut field = |kind: u8, data: &[u8]| {
            if data.len() < 30 {
                // Checked above.
                #[allow(clippy::cast_possible_truncation)]
                fields.push([&[data.len() as u8 + 1, kind][..], data].concat());
            }
        };
        field(0x01, &[self.flags.unwrap_or(0x06)]);
        for (company, data) in &self.manufacturer {
            field(0xff, &[&company.to_le_bytes()[..], data].concat());
        }
        for (uuid, data) in &self.service_data {
            let uuid = uuid.wire();
            field(
                if uuid.len() == 2 { 0x16 } else { 0x21 },
                &[&uuid[..], data].concat(),
            );
        }
        let short: Vec<u8> = self
            .uuids
            .iter()
            .filter_map(|uuid| uuid.as_short())
            .take(14)
            .flat_map(u16::to_le_bytes)
            .collect();
        if !short.is_empty() {
            field(0x03, &short);
        }
        if let Some(long) = self.uuids.iter().find(|uuid| uuid.as_short().is_none()) {
            field(0x07, &long.wire());
        }
        if let Some(name) = &self.name {
            let whole = name.len() <= 29;
            let mut end = name.len().min(29);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            field(if whole { 0x09 } else { 0x08 }, &name.as_bytes()[..end]);
        }
        if let Some(power) = self.power {
            field(0x0a, &power.to_le_bytes());
        }
        if let Some(appearance) = self.appearance {
            field(0x19, &appearance.to_le_bytes());
        }
        let mut packets = [Vec::new(), Vec::new()];
        for field in fields {
            // The flags come first; what fits neither is left out.
            if let Some(packet) = packets
                .iter_mut()
                .find(|packet| packet.len() + field.len() <= 31)
            {
                packet.extend(field);
            }
        }
        packets
    }
}

/// A device the host knows.
#[derive(Clone, Debug)]
pub struct Device {
    pub path: String,
    pub connected: bool,
    /// The host plays sound over it.
    pub audio: bool,
}

/// BlueZ on a bus connection of its own.
#[derive(Clone)]
pub struct Bluez(Connection);

impl Bluez {
    pub fn connect() -> zbus::Result<Self> {
        zbus::blocking::connection::Builder::system()?
            .method_timeout(TIMEOUT)
            .build()
            .map(Self)
    }

    fn objects(&self) -> zbus::Result<Objects> {
        self.0
            .call_method(Some(BLUEZ), "/", Some(OBJECTS), "GetManagedObjects", &())?
            .body()
            .deserialize()
    }

    fn property<T: TryFrom<OwnedValue>>(
        &self,
        path: &str,
        interface: &str,
        name: &str,
    ) -> Option<T> {
        self.0
            .call_method(
                Some(BLUEZ),
                path,
                Some(PROPERTIES),
                "Get",
                &(interface, name),
            )
            .ok()?
            .body()
            .deserialize::<OwnedValue>()
            .ok()
            .and_then(|value| T::try_from(value).ok())
    }

    /// The device of this address, once the host has seen it.
    pub fn device(&self, wanted: &Address) -> Option<Device> {
        self.objects()
            .ok()?
            .into_iter()
            .find_map(|(path, interfaces)| {
                let device = interfaces.get(DEVICE)?;
                if get::<&str>(device, "Address").and_then(address)? != *wanted {
                    return None;
                }
                let audio = strings(device, "UUIDs")
                    .iter()
                    .any(|uuid| AUDIO.iter().any(|profile| uuid.starts_with(profile)));
                Some(Device {
                    path: path.to_string(),
                    connected: get(device, "Connected").unwrap_or(false),
                    audio,
                })
            })
    }

    /// The name the host knows a device by.
    pub fn name(&self, address: &Address) -> Option<String> {
        self.property(&self.device(address)?.path, DEVICE, "Name")
    }

    pub fn connect_device(&self, path: &str) -> zbus::Result<()> {
        self.0
            .call_method(Some(BLUEZ), path, Some(DEVICE), "Connect", &())
            .map(drop)
    }

    pub fn disconnect_device(&self, path: &str) {
        let _ = self
            .0
            .call_method(Some(BLUEZ), path, Some(DEVICE), "Disconnect", &());
    }

    pub fn is_connected(&self, path: &str) -> bool {
        self.property(path, DEVICE, "Connected").unwrap_or(false)
    }

    pub fn is_resolved(&self, path: &str) -> bool {
        self.property(path, DEVICE, "ServicesResolved")
            .unwrap_or(false)
    }

    /// The services of a connected device and the MTU of its link.
    pub fn services(&self, device: &str) -> zbus::Result<(Vec<Service>, u16)> {
        Ok(services_of(&self.objects()?, device))
    }

    /// The changes of a characteristic, one a packet, while the socket lives.
    fn acquire(&self, path: &str) -> zbus::Result<OwnedFd> {
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        let (fd, _mtu): (zbus::zvariant::OwnedFd, u16) = self
            .0
            .call_method(
                Some(BLUEZ),
                path,
                Some(CHARACTERISTIC),
                "AcquireNotify",
                &(options,),
            )?
            .body()
            .deserialize()?;
        Ok(fd.into())
    }
}

/// The handle at the end of a path: `.../service000a/char000b`.
fn handle(path: &str, kind: &str) -> Option<u16> {
    let digits = path.rsplit('/').next()?.strip_prefix(kind)?;
    // Room for what belongs behind it.
    u16::from_str_radix(digits, 16)
        .ok()
        .filter(|handle| (1..0xfff0).contains(handle))
}

fn services_of(objects: &Objects, device: &str) -> (Vec<Service>, u16) {
    let below = |parent: &str| {
        let parent = format!("{parent}/");
        objects
            .iter()
            .filter(move |(path, _)| {
                path.strip_prefix(parent.as_str())
                    .is_some_and(|rest| !rest.contains('/'))
            })
            .map(|(path, interfaces)| (path.as_str(), interfaces))
    };
    let uuid = |interfaces: &Interfaces, interface: &str| {
        Uuid::parse(get::<&str>(interfaces.get(interface)?, "UUID")?)
    };
    let mut mtu = 0;
    let mut services: Vec<Service> = below(device)
        .filter_map(|(path, interfaces)| {
            let characteristics = below(path)
                .filter_map(|(path, interfaces)| {
                    let own = interfaces.get(CHARACTERISTIC)?;
                    mtu = mtu.max(get(own, "MTU").unwrap_or(0));
                    let descriptors = below(path)
                        .filter_map(|(path, interfaces)| {
                            Some(Descriptor {
                                handle: handle(path, "desc")?,
                                uuid: uuid(interfaces, "org.bluez.GattDescriptor1")?,
                                place: Place::Bus(path.to_owned()),
                            })
                        })
                        .collect();
                    Some(Characteristic {
                        handle: handle(path, "char")?,
                        uuid: uuid(interfaces, CHARACTERISTIC)?,
                        properties: properties(&strings(own, "Flags")),
                        place: Place::Bus(path.to_owned()),
                        descriptors,
                    })
                })
                .collect();
            Some(Service {
                handle: handle(path, "service")?,
                uuid: uuid(interfaces, "org.bluez.GattService1")?,
                characteristics,
            })
        })
        .collect();
    // BlueZ keeps the device's name and battery service to itself.
    let own = objects
        .iter()
        .find_map(|(path, interfaces)| (path.as_str() == device).then_some(interfaces));
    let has = |uuid| {
        services
            .iter()
            .any(|service: &Service| service.uuid == uuid)
    };
    let single = |handle, service, uuid, place| Service {
        handle,
        uuid: Uuid::short(service),
        characteristics: vec![Characteristic {
            handle: handle + 1,
            uuid: Uuid::short(uuid),
            properties: 0x02,
            place,
            descriptors: Vec::new(),
        }],
    };
    let first = services
        .iter()
        .map(|service| service.handle)
        .min()
        .unwrap_or(u16::MAX);
    let last = services
        .iter()
        .flat_map(|service| {
            service.characteristics.iter().flat_map(|one| {
                one.descriptors
                    .iter()
                    .map(|descriptor| descriptor.handle)
                    .chain([one.handle + 2])
            })
        })
        .chain(services.iter().map(|service| service.handle))
        .max()
        .unwrap_or(3);
    let battery = own.is_some_and(|own| own.contains_key(BATTERY)) && !has(Uuid::short(0x180f));
    let name = first > 3 && !has(Uuid::short(0x1800));
    if battery && last < 0xffe0 {
        services.push(single(last + 1, 0x180f, 0x2a19, Place::Battery));
    }
    if name {
        services.push(single(1, 0x1800, 0x2a00, Place::Name));
    }
    (services, if mtu == 0 { 247 } else { mtu })
}

/// The ATT error code BlueZ's refusal stands for.
fn refusal(error: &zbus::Error, missing: u8) -> u8 {
    let zbus::Error::MethodError(name, text, _) = error else {
        return error::UNLIKELY;
    };
    match name.as_str().rsplit('.').next().unwrap_or_default() {
        "NotPermitted" => missing,
        "NotAuthorized" => error::INSUFFICIENT_AUTHENTICATION,
        "NotSupported" => error::REQUEST_NOT_SUPPORTED,
        "InvalidOffset" => error::INVALID_OFFSET,
        "InvalidValueLength" => error::INVALID_LENGTH,
        // "Operation failed with ATT error: 0x80 (Unknown)"
        _ => text
            .as_deref()
            .and_then(|text| text.split("0x").nth(1))
            .and_then(|code| u8::from_str_radix(code.get(..2)?, 16).ok())
            .filter(|code| *code != 0)
            .unwrap_or(error::UNLIKELY),
    }
}

/// A connected device's values.
pub struct Values<F> {
    pub bluez: Bluez,
    pub device: String,
    /// Has the changes that come over a socket sent to Android as the value
    /// of a handle; the socket is shut down when Android wants no more.
    pub follow: F,
    pub following: HashMap<u16, OwnedFd>,
}

impl<F: FnMut(u16, OwnedFd)> Io for Values<F> {
    fn read(&mut self, place: &Place) -> Result<Vec<u8>, u8> {
        match place {
            Place::Bus(path) => {
                let options: HashMap<&str, Value<'_>> = HashMap::new();
                self.bluez
                    .0
                    .call_method(
                        Some(BLUEZ),
                        path.as_str(),
                        Some(interface(path)),
                        "ReadValue",
                        &(options,),
                    )
                    .and_then(|reply| reply.body().deserialize())
                    .map_err(|error| refusal(&error, error::READ_NOT_PERMITTED))
            }
            Place::Battery => self
                .bluez
                .property::<u8>(&self.device, BATTERY, "Percentage")
                .map(|percent| vec![percent])
                .ok_or(error::UNLIKELY),
            Place::Name => Ok(self
                .bluez
                .property::<String>(&self.device, DEVICE, "Alias")
                .unwrap_or_default()
                .into_bytes()),
        }
    }

    fn write(&mut self, place: &Place, value: &[u8], answered: bool) -> Result<(), u8> {
        let Place::Bus(path) = place else {
            return Err(error::WRITE_NOT_PERMITTED);
        };
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        if path
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with("char"))
        {
            options.insert(
                "type",
                Value::from(if answered { "request" } else { "command" }),
            );
        }
        self.bluez
            .0
            .call_method(
                Some(BLUEZ),
                path.as_str(),
                Some(interface(path)),
                "WriteValue",
                &(value, options),
            )
            .map(drop)
            .map_err(|error| refusal(&error, error::WRITE_NOT_PERMITTED))
    }

    fn tell(&mut self, handle: u16, place: &Place, on: bool) -> Result<(), u8> {
        // Dropped here, shut down there: the reader's copy sees the end.
        if let Some(socket) = self.following.remove(&handle) {
            shut(&socket);
        }
        let Place::Bus(path) = place else {
            return Ok(());
        };
        if !on {
            return Ok(());
        }
        let socket = self
            .bluez
            .acquire(path)
            .map_err(|error| refusal(&error, error::WRITE_NOT_PERMITTED))?;
        let ours = socket.try_clone().map_err(|_| error::UNLIKELY)?;
        self.following.insert(handle, ours);
        (self.follow)(handle, socket);
        Ok(())
    }
}

impl<F> Drop for Values<F> {
    fn drop(&mut self) {
        for socket in self.following.values() {
            shut(socket);
        }
    }
}

fn shut(socket: &OwnedFd) {
    use std::os::fd::AsRawFd;
    // SAFETY: an open socket of this process.
    unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
}

fn interface(path: &str) -> &'static str {
    if path
        .rsplit('/')
        .next()
        .is_some_and(|name| name.starts_with("desc"))
    {
        "org.bluez.GattDescriptor1"
    } else {
        CHARACTERISTIC
    }
}

async fn session() -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::system()?
        .method_timeout(Duration::from_secs(10))
        .build()
        .await
}

fn signals(interface: &'static str) -> zbus::Result<MatchRule<'static>> {
    Ok(MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(BLUEZ)?
        .interface(interface)?
        .build())
}

async fn cancelled(cancel: &async_channel::Receiver<()>) {
    // An error is the sender gone, which cancels as well.
    let _ = cancel.recv().await;
}

/// Searches low-energy devices until `cancel`, telling `report` each one as
/// often as it is heard.
pub async fn search(
    cancel: &async_channel::Receiver<()>,
    report: &mut dyn FnMut(&Seen),
) -> zbus::Result<()> {
    let bus = session().await?;
    let changes = MessageStream::for_match_rule(signals(PROPERTIES)?, &bus, Some(512)).await?;
    let finds = MessageStream::for_match_rule(signals(OBJECTS)?, &bus, Some(512)).await?;
    let mut messages = future_streams(changes, finds);
    let objects: Objects = bus
        .call_method(Some(BLUEZ), "/", Some(OBJECTS), "GetManagedObjects", &())
        .await?
        .body()
        .deserialize()?;
    let adapter = objects
        .iter()
        .find(|(_, interfaces)| interfaces.contains_key(ADAPTER))
        .map(|(path, _)| path.clone())
        .ok_or_else(|| zbus::Error::Failure("the host has no Bluetooth adapter".into()))?;
    let mut known: HashMap<OwnedObjectPath, Seen> = HashMap::new();
    for (path, interfaces) in &objects {
        if let Some(device) = interfaces.get(DEVICE) {
            let mut seen = Seen::default();
            // One another search just heard has its strength; the others are
            // only remembered.
            if seen.update(device) && seen.rssi.is_some() {
                report(&seen);
            }
            known.insert(path.clone(), seen);
        }
    }
    let filter: HashMap<&str, Value<'_>> = HashMap::from([
        ("Transport", Value::from("le")),
        ("DuplicateData", Value::from(true)),
    ]);
    bus.call_method(
        Some(BLUEZ),
        &adapter,
        Some(ADAPTER),
        "SetDiscoveryFilter",
        &(filter,),
    )
    .await?;
    bus.call_method(Some(BLUEZ), &adapter, Some(ADAPTER), "StartDiscovery", &())
        .await?;
    loop {
        let message = future::or(async { messages.next().await }, async {
            cancelled(cancel).await;
            None
        })
        .await;
        let Some(message) = message else { break };
        let Ok(message) = message else { continue };
        let header = message.header();
        let member = header.member().map(|member| member.as_str().to_owned());
        match member.as_deref() {
            Some("PropertiesChanged") => {
                let Some(path) = header.path() else { continue };
                let body = message.body();
                let Ok((interface, changed, _)) =
                    body.deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                else {
                    continue;
                };
                if interface == DEVICE
                    && let Some(seen) = known.get_mut(&OwnedObjectPath::from(path.to_owned()))
                    && seen.update(&changed)
                {
                    report(seen);
                }
            }
            Some("InterfacesAdded") => {
                let body = message.body();
                let Ok((path, interfaces)) = body.deserialize::<(OwnedObjectPath, Interfaces)>()
                else {
                    continue;
                };
                if let Some(device) = interfaces.get(DEVICE) {
                    let mut seen = Seen::default();
                    if seen.update(device) {
                        report(&seen);
                    }
                    known.insert(path, seen);
                }
            }
            Some("InterfacesRemoved") => {
                let body = message.body();
                if let Ok((path, interfaces)) = body.deserialize::<(OwnedObjectPath, Vec<String>)>()
                    && interfaces.iter().any(|interface| interface == DEVICE)
                {
                    known.remove(&path);
                }
            }
            _ => {}
        }
    }
    let _ = bus
        .call_method(Some(BLUEZ), &adapter, Some(ADAPTER), "StopDiscovery", &())
        .await;
    Ok(())
}

fn future_streams(
    one: MessageStream,
    other: MessageStream,
) -> impl futures_lite::Stream<Item = zbus::Result<zbus::Message>> + Unpin {
    futures_lite::stream::race(one, other)
}

/// Waits until the device is no longer connected; false when `cancel` was
/// first.
pub async fn gone(path: &str, cancel: &async_channel::Receiver<()>) -> zbus::Result<bool> {
    let bus = session().await?;
    let mut changes = MessageStream::for_match_rule(signals(PROPERTIES)?, &bus, Some(512)).await?;
    let now: bool = bus
        .call_method(
            Some(BLUEZ),
            path,
            Some(PROPERTIES),
            "Get",
            &(DEVICE, "Connected"),
        )
        .await?
        .body()
        .deserialize::<OwnedValue>()
        .and_then(|value| bool::try_from(value).map_err(zbus::Error::from))?;
    if !now {
        return Ok(true);
    }
    loop {
        let message = future::or(async { changes.next().await }, async {
            cancelled(cancel).await;
            None
        })
        .await;
        let Some(message) = message else {
            return Ok(false);
        };
        let Ok(message) = message else { continue };
        if message.header().path().is_none_or(|of| of.as_str() != path) {
            continue;
        }
        let body = message.body();
        if let Ok((interface, changed, _)) =
            body.deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
            && interface == DEVICE
            && get(&changed, "Connected") == Some(false)
        {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(value: impl Into<Value<'static>>) -> OwnedValue {
        value.into().try_to_owned().unwrap()
    }

    #[test]
    fn addresses_are_turned_round() {
        assert_eq!(
            address("C0:11:22:33:44:55"),
            Some([0x55, 0x44, 0x33, 0x22, 0x11, 0xc0])
        );
        assert_eq!(address("C0:11:22:33:44"), None);
        assert_eq!(address("C0:11:22:33:44:55:66"), None);
        assert_eq!(address("nonsense"), None);
    }

    #[test]
    fn what_was_advertised_is_put_together_again() {
        let mut seen = Seen::default();
        let strength = HashMap::from([("RSSI".to_owned(), owned(-61i16))]);
        assert!(seen.update(&strength));
        let data = HashMap::from([(0x004cu16, Value::from(vec![2u8, 21, 7]))]);
        let rest = HashMap::from([
            ("Address".to_owned(), owned("C0:11:22:33:44:55")),
            ("AddressType".to_owned(), owned("random")),
            ("Name".to_owned(), owned("Armband")),
            ("ManufacturerData".to_owned(), owned(data)),
            (
                "UUIDs".to_owned(),
                owned(vec![
                    "0000180d-0000-1000-8000-00805f9b34fb".to_owned(),
                    "6e400001-b5a3-f393-e0a9-e50e24dcca9e".to_owned(),
                ]),
            ),
        ]);
        assert!(seen.update(&rest));
        assert_eq!(
            (seen.rssi, seen.random, seen.address[5]),
            (Some(-61), true, 0xc0)
        );
        let [first, second] = seen.advertisement();
        assert_eq!(first[..3], [2, 0x01, 0x06]);
        assert_eq!(first[3..10], [6, 0xff, 0x4c, 0, 2, 21, 7]);
        assert_eq!(first[10..14], [3, 0x03, 0x0d, 0x18]);
        assert_eq!(second[..2], [17, 0x07]);
        assert!(first.len() <= 31 && second.len() <= 31);
        // Nine bytes of a name still fit the first.
        assert_eq!(&first[14..], b"\x08\x09Armband");
        assert!(!seen.update(&HashMap::from([("Name".to_owned(), owned("x"))])));
    }

    #[test]
    fn bluezs_objects_become_services() {
        let device = "/org/bluez/hci0/dev_C0_11_22_33_44_55";
        let uuid = |short: u16| format!("0000{short:04x}-0000-1000-8000-00805f9b34fb");
        let mut objects = Objects::new();
        let mut put = |path: String, interface: &str, properties: Vec<(&str, OwnedValue)>| {
            objects
                .entry(OwnedObjectPath::try_from(path).unwrap())
                .or_default()
                .insert(
                    interface.to_owned(),
                    properties
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), value))
                        .collect(),
                );
        };
        put(
            device.into(),
            DEVICE,
            vec![("Address", owned("C0:11:22:33:44:55"))],
        );
        put(device.into(), BATTERY, vec![("Percentage", owned(87u8))]);
        put(
            format!("{device}/service000a"),
            "org.bluez.GattService1",
            vec![("UUID", owned(uuid(0x180d)))],
        );
        put(
            format!("{device}/service000a/char000b"),
            CHARACTERISTIC,
            vec![
                ("UUID", owned(uuid(0x2a37))),
                ("Flags", owned(vec!["notify".to_owned(), "read".to_owned()])),
                ("MTU", owned(185u16)),
            ],
        );
        put(
            format!("{device}/service000a/char000b/desc000d"),
            "org.bluez.GattDescriptor1",
            vec![("UUID", owned(uuid(0x2902)))],
        );
        // Another device's.
        put(
            "/org/bluez/hci0/dev_C0_11_22_33_44_56/service0001".into(),
            "org.bluez.GattService1",
            vec![("UUID", owned(uuid(0x1812)))],
        );
        let (mut services, mtu) = services_of(&objects, device);
        services.sort_by_key(|service| service.handle);
        assert_eq!(mtu, 185);
        let handles: Vec<(u16, Option<u16>)> = services
            .iter()
            .map(|service| (service.handle, service.uuid.as_short()))
            .collect();
        assert_eq!(
            handles,
            [
                (1, Some(0x1800)),
                (0x0a, Some(0x180d)),
                (0x0e, Some(0x180f))
            ]
        );
        let heart = &services[1].characteristics[0];
        assert_eq!(
            (heart.handle, heart.properties, heart.descriptors[0].handle),
            (0x0b, 0x12, 0x0d)
        );
    }
}
