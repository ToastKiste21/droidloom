//! A peripheral's attributes as its radio link would show them.
//!
//! BlueZ holds the link and has read the peripheral's services already; it
//! shows them on the bus with the handles they have over the air. This builds
//! the attribute table back from them and answers Android's ATT requests as
//! the peripheral would, reading and writing values through [`Io`].

use std::collections::HashMap;

/// ATT error codes used here.
pub mod error {
    pub const INVALID_HANDLE: u8 = 0x01;
    pub const READ_NOT_PERMITTED: u8 = 0x02;
    pub const WRITE_NOT_PERMITTED: u8 = 0x03;
    pub const INVALID_PDU: u8 = 0x04;
    pub const INSUFFICIENT_AUTHENTICATION: u8 = 0x05;
    pub const REQUEST_NOT_SUPPORTED: u8 = 0x06;
    pub const INVALID_OFFSET: u8 = 0x07;
    pub const NOT_FOUND: u8 = 0x0a;
    pub const INVALID_LENGTH: u8 = 0x0d;
    pub const UNLIKELY: u8 = 0x0e;
}

/// The largest MTU Android's stack asks for.
pub const MAX_MTU: u16 = 517;
/// The MTU before any exchange.
const DEFAULT_MTU: u16 = 23;
/// Longest attribute value.
const MAX_VALUE: usize = 512;

const PRIMARY: u16 = 0x2800;
const CHARACTERISTIC: u16 = 0x2803;
const CLIENT_CONFIGURATION: u16 = 0x2902;

/// A UUID, most significant byte first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Uuid(pub [u8; 16]);

impl Uuid {
    /// Everything of a 16-bit UUID's long form but those 16 bits.
    const BASE: [u8; 16] = [
        0, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0x80, 0x5f, 0x9b, 0x34, 0xfb,
    ];

    /// The long form of a 16-bit UUID.
    pub const fn short(value: u16) -> Self {
        let mut bytes = Self::BASE;
        [bytes[2], bytes[3]] = value.to_be_bytes();
        Self(bytes)
    }

    /// `0000180f-0000-1000-8000-00805f9b34fb`.
    pub fn parse(text: &str) -> Option<Self> {
        let digits: Vec<u8> = text.bytes().filter(|byte| *byte != b'-').collect();
        if digits.len() != 32 {
            return None;
        }
        let mut bytes = [0; 16];
        for (byte, pair) in bytes.iter_mut().zip(digits.chunks_exact(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(Self(bytes))
    }

    /// Its 16-bit form, if it has one.
    pub fn as_short(self) -> Option<u16> {
        let value = u16::from_be_bytes([self.0[2], self.0[3]]);
        (Self::short(value) == self).then_some(value)
    }

    /// As it goes over the air: least significant byte first, 2 or 16 bytes.
    pub fn wire(self) -> Vec<u8> {
        self.as_short().map_or_else(
            || self.0.iter().rev().copied().collect(),
            |short| short.to_le_bytes().to_vec(),
        )
    }

    fn from_wire(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [low, high] => Some(Self::short(u16::from_le_bytes([*low, *high]))),
            _ => {
                let mut value: [u8; 16] = bytes.try_into().ok()?;
                value.reverse();
                Some(Self(value))
            }
        }
    }
}

/// Where a value lives.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Place {
    /// A characteristic or descriptor on the bus.
    Bus(String),
    /// The battery level, which BlueZ keeps to itself.
    Battery,
    /// The device's name, likewise.
    Name,
}

/// A descriptor BlueZ shows.
#[derive(Clone, Debug)]
pub struct Descriptor {
    pub handle: u16,
    pub uuid: Uuid,
    pub place: Place,
}

/// A characteristic BlueZ shows.
#[derive(Clone, Debug)]
pub struct Characteristic {
    pub handle: u16,
    pub uuid: Uuid,
    /// ATT property bits.
    pub properties: u8,
    pub place: Place,
    pub descriptors: Vec<Descriptor>,
}

/// A service BlueZ shows.
#[derive(Clone, Debug)]
pub struct Service {
    pub handle: u16,
    pub uuid: Uuid,
    pub characteristics: Vec<Characteristic>,
}

/// The property bits of BlueZ's flag names.
pub fn properties(flags: &[String]) -> u8 {
    flags.iter().fold(0, |bits, flag| {
        bits | match flag.as_str() {
            "broadcast" => 0x01,
            "read" => 0x02,
            "write-without-response" => 0x04,
            "write" => 0x08,
            "notify" => 0x10,
            "indicate" => 0x20,
            "authenticated-signed-writes" => 0x40,
            "extended-properties" => 0x80,
            _ => 0,
        }
    })
}

const TELLS: u8 = 0x30;

#[derive(Clone, Debug)]
enum Kind {
    Service {
        uuid: Uuid,
        end: u16,
    },
    Characteristic {
        properties: u8,
        value: u16,
        uuid: Uuid,
    },
    Value {
        uuid: Uuid,
        place: Place,
    },
    /// Whether the value `value` tells of its changes.
    Configuration {
        value: u16,
        place: Place,
    },
}

#[derive(Clone, Debug)]
struct Attribute {
    handle: u16,
    kind: Kind,
}

impl Attribute {
    fn uuid(&self) -> Uuid {
        match self.kind {
            Kind::Service { .. } => Uuid::short(PRIMARY),
            Kind::Characteristic { .. } => Uuid::short(CHARACTERISTIC),
            Kind::Value { uuid, .. } => uuid,
            Kind::Configuration { .. } => Uuid::short(CLIENT_CONFIGURATION),
        }
    }
}

/// How values are reached.
pub trait Io {
    /// The value at `place`, or an ATT error code.
    fn read(&mut self, place: &Place) -> Result<Vec<u8>, u8>;
    /// Writes it, waiting for the peripheral's answer if `answered`.
    fn write(&mut self, place: &Place, value: &[u8], answered: bool) -> Result<(), u8>;
    /// Has changes of the value `handle` told, or no longer.
    fn tell(&mut self, handle: u16, place: &Place, on: bool) -> Result<(), u8>;
}

/// The peripheral's side of one ATT bearer.
pub struct Server {
    attributes: Vec<Attribute>,
    mtu: u16,
    /// What the host's own link takes.
    link_mtu: u16,
    /// The value a long read goes on in.
    long: Option<(u16, Vec<u8>)>,
    prepared: Vec<(u16, u16, Vec<u8>)>,
    configured: HashMap<u16, u16>,
}

fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]))
}

fn refuse(request: u8, handle: u16, code: u8) -> Vec<u8> {
    let [low, high] = handle.to_le_bytes();
    vec![0x01, request, low, high, code]
}

impl Server {
    /// A server for `services`, which come in any order.
    pub fn new(mut services: Vec<Service>, link_mtu: u16) -> Self {
        services.sort_by_key(|service| service.handle);
        let mut attributes = Vec::new();
        let ends: Vec<u16> = services
            .iter()
            .skip(1)
            .map(|next| next.handle - 1)
            .chain([u16::MAX])
            .collect();
        for (mut service, end) in services.into_iter().zip(ends) {
            attributes.push(Attribute {
                handle: service.handle,
                kind: Kind::Service {
                    uuid: service.uuid,
                    end,
                },
            });
            service.characteristics.sort_by_key(|one| one.handle);
            let limits: Vec<u16> = service
                .characteristics
                .iter()
                .skip(1)
                .map(|next| next.handle)
                .chain([end])
                .collect();
            for (mut one, limit) in service.characteristics.into_iter().zip(limits) {
                let value = one.handle + 1;
                attributes.push(Attribute {
                    handle: one.handle,
                    kind: Kind::Characteristic {
                        properties: one.properties,
                        value,
                        uuid: one.uuid,
                    },
                });
                attributes.push(Attribute {
                    handle: value,
                    kind: Kind::Value {
                        uuid: one.uuid,
                        place: one.place.clone(),
                    },
                });
                one.descriptors.sort_by_key(|descriptor| descriptor.handle);
                let configuration = Uuid::short(CLIENT_CONFIGURATION);
                let mut shown = false;
                for descriptor in one.descriptors {
                    let kind = if descriptor.uuid == configuration {
                        shown = true;
                        Kind::Configuration {
                            value,
                            place: one.place.clone(),
                        }
                    } else {
                        Kind::Value {
                            uuid: descriptor.uuid,
                            place: descriptor.place,
                        }
                    };
                    attributes.push(Attribute {
                        handle: descriptor.handle,
                        kind,
                    });
                }
                // A value that tells has one; where BlueZ keeps it back,
                // Android still has to find it.
                let last = attributes.last().map_or(value, |last| last.handle);
                if one.properties & TELLS != 0 && !shown && last < limit {
                    attributes.push(Attribute {
                        handle: last + 1,
                        kind: Kind::Configuration {
                            value,
                            place: one.place,
                        },
                    });
                }
            }
        }
        attributes.sort_by_key(|attribute| attribute.handle);
        attributes.dedup_by_key(|attribute| attribute.handle);
        Self {
            attributes,
            mtu: DEFAULT_MTU,
            link_mtu: link_mtu.clamp(DEFAULT_MTU, MAX_MTU),
            long: None,
            prepared: Vec::new(),
            configured: HashMap::new(),
        }
    }

    /// The most bytes one PDU to Android has.
    pub fn mtu(&self) -> usize {
        usize::from(self.mtu)
    }

    fn at(&self, handle: u16) -> Option<&Attribute> {
        let index = self
            .attributes
            .binary_search_by_key(&handle, |attribute| attribute.handle)
            .ok()?;
        self.attributes.get(index)
    }

    fn between(&self, start: u16, end: u16) -> impl Iterator<Item = &Attribute> {
        self.attributes
            .iter()
            .filter(move |attribute| (start..=end).contains(&attribute.handle))
    }

    /// `head`, then as many of `entries` as fit, all as long as the first.
    fn list(&self, head: &[u8], entries: impl Iterator<Item = Vec<u8>>, sized: bool) -> Vec<u8> {
        let mut answer = head.to_vec();
        let mut length = None;
        for entry in entries {
            let first = *length.get_or_insert(entry.len());
            // The length is one byte.
            if entry.len() != first || first > 255 {
                break;
            }
            if answer.len() == head.len() && sized {
                // Checked above.
                #[allow(clippy::cast_possible_truncation)]
                answer.push(first as u8);
            }
            if answer.len() + entry.len() > self.mtu() {
                break;
            }
            answer.extend(entry);
        }
        answer
    }

    /// The answer to `pdu`, if it asks for one.
    pub fn answer(&mut self, pdu: &[u8], io: &mut dyn Io) -> Option<Vec<u8>> {
        let (&request, body) = pdu.split_first()?;
        // Bit 6 is a command: nothing comes back, whatever happens.
        let command = request & 0x40 != 0;
        let first = word(body, 0).unwrap_or(0);
        let answer = match request {
            0x02 => self.exchange_mtu(body),
            0x04 => self.find_information(body),
            0x06 => self.find_by_value(body),
            0x08 => self.read_by_type(body, io),
            0x0a => self.read(body, false, io),
            0x0c => self.read(body, true, io),
            0x10 => self.read_by_group(body),
            0x12 => self.write(body, true, io).map(|()| vec![0x13]),
            0x52 => self.write(body, false, io).map(|()| Vec::new()),
            0x16 => self.prepare(body),
            0x18 => self.execute(body, io),
            // A confirmation, or a signed write no key exists for.
            0x1e | 0xd2 => return None,
            _ => Err((0, error::REQUEST_NOT_SUPPORTED)),
        };
        if command {
            return None;
        }
        Some(answer.unwrap_or_else(|(handle, code)| {
            refuse(request, if handle == 0 { first } else { handle }, code)
        }))
    }

    fn exchange_mtu(&mut self, body: &[u8]) -> Result<Vec<u8>, (u16, u8)> {
        let theirs = word(body, 0).ok_or((0, error::INVALID_PDU))?;
        self.mtu = theirs.clamp(DEFAULT_MTU, self.link_mtu);
        let [low, high] = self.link_mtu.to_le_bytes();
        Ok(vec![0x03, low, high])
    }

    fn range(body: &[u8]) -> Result<(u16, u16), (u16, u8)> {
        let (start, end) = word(body, 0)
            .zip(word(body, 2))
            .ok_or((0, error::INVALID_PDU))?;
        if start == 0 || start > end {
            return Err((start, error::INVALID_HANDLE));
        }
        Ok((start, end))
    }

    fn find_information(&self, body: &[u8]) -> Result<Vec<u8>, (u16, u8)> {
        let (start, end) = Self::range(body)?;
        let mut found = self
            .between(start, end)
            .map(|attribute| (attribute.handle, attribute.uuid().wire()))
            .peekable();
        let short = found.peek().ok_or((start, error::NOT_FOUND))?.1.len() == 2;
        let entries = found.map(|(handle, uuid)| [&handle.to_le_bytes()[..], &uuid].concat());
        Ok(self.list(&[0x05, if short { 1 } else { 2 }], entries, false))
    }

    fn services(&self, start: u16, end: u16) -> impl Iterator<Item = (u16, u16, Uuid)> {
        self.between(start, end)
            .filter_map(|attribute| match attribute.kind {
                Kind::Service { uuid, end } => Some((attribute.handle, end, uuid)),
                _ => None,
            })
    }

    fn find_by_value(&self, body: &[u8]) -> Result<Vec<u8>, (u16, u8)> {
        let (start, end) = Self::range(body)?;
        let wanted = Uuid::from_wire(&body[body.len().min(6)..]);
        if word(body, 4) != Some(PRIMARY) || wanted.is_none() {
            return Err((start, error::NOT_FOUND));
        }
        let entries = self
            .services(start, end)
            .filter(|(_, _, uuid)| Some(*uuid) == wanted)
            .map(|(handle, end, _)| [handle.to_le_bytes(), end.to_le_bytes()].concat());
        let answer = self.list(&[0x07], entries, false);
        if answer.len() == 1 {
            return Err((start, error::NOT_FOUND));
        }
        Ok(answer)
    }

    fn read_by_group(&self, body: &[u8]) -> Result<Vec<u8>, (u16, u8)> {
        let (start, end) = Self::range(body)?;
        // Secondary services are not on the bus.
        if Uuid::from_wire(&body[4..]) != Some(Uuid::short(PRIMARY)) {
            return Err((start, error::NOT_FOUND));
        }
        let entries = self.services(start, end).map(|(handle, end, uuid)| {
            [&handle.to_le_bytes()[..], &end.to_le_bytes(), &uuid.wire()].concat()
        });
        let answer = self.list(&[0x11], entries, true);
        if answer.len() == 1 {
            return Err((start, error::NOT_FOUND));
        }
        Ok(answer)
    }

    fn read_by_type(&self, body: &[u8], io: &mut dyn Io) -> Result<Vec<u8>, (u16, u8)> {
        let (start, end) = Self::range(body)?;
        let wanted = Uuid::from_wire(&body[4..]).ok_or((start, error::INVALID_PDU))?;
        if wanted == Uuid::short(CHARACTERISTIC) {
            let entries = self.between(start, end).filter_map(|attribute| {
                let Kind::Characteristic {
                    properties,
                    value,
                    uuid,
                } = attribute.kind
                else {
                    return None;
                };
                Some(
                    [
                        &attribute.handle.to_le_bytes()[..],
                        &[properties],
                        &value.to_le_bytes(),
                        &uuid.wire(),
                    ]
                    .concat(),
                )
            });
            let answer = self.list(&[0x09], entries, true);
            if answer.len() > 1 {
                return Ok(answer);
            }
            return Err((start, error::NOT_FOUND));
        }
        // Reading a value by its type: the first one; Android asks on from
        // behind it.
        let (handle, place) = self
            .between(start, end)
            .find_map(|attribute| match &attribute.kind {
                Kind::Value { uuid, place } if *uuid == wanted => Some((attribute.handle, place)),
                _ => None,
            })
            .ok_or((start, error::NOT_FOUND))?;
        let mut value = io.read(place).map_err(|code| (handle, code))?;
        value.truncate((self.mtu() - 4).min(253));
        let entry = [&handle.to_le_bytes()[..], &value].concat();
        Ok(self.list(&[0x09], std::iter::once(entry), true))
    }

    fn read(&mut self, body: &[u8], go_on: bool, io: &mut dyn Io) -> Result<Vec<u8>, (u16, u8)> {
        let handle = word(body, 0).ok_or((0, error::INVALID_PDU))?;
        let offset = if go_on {
            usize::from(word(body, 2).ok_or((handle, error::INVALID_PDU))?)
        } else {
            0
        };
        let attribute = self.at(handle).ok_or((handle, error::INVALID_HANDLE))?;
        let value = match &attribute.kind {
            Kind::Service { uuid, .. } => uuid.wire(),
            Kind::Characteristic {
                properties,
                value,
                uuid,
            } => [&[*properties][..], &value.to_le_bytes(), &uuid.wire()].concat(),
            Kind::Configuration { .. } => self
                .configured
                .get(&handle)
                .copied()
                .unwrap_or(0)
                .to_le_bytes()
                .to_vec(),
            // The rest of a long value is of the same reading.
            Kind::Value { .. }
                if offset > 0 && self.long.as_ref().is_some_and(|(of, _)| *of == handle) =>
            {
                self.long.take().map(|(_, value)| value).unwrap_or_default()
            }
            Kind::Value { place, .. } => io.read(place).map_err(|code| (handle, code))?,
        };
        let rest = value.get(offset..).ok_or((handle, error::INVALID_OFFSET))?;
        let part = &rest[..rest.len().min(self.mtu() - 1)];
        let answer = [&[if go_on { 0x0d } else { 0x0b }][..], part].concat();
        self.long = Some((handle, value));
        Ok(answer)
    }

    fn write(&mut self, body: &[u8], answered: bool, io: &mut dyn Io) -> Result<(), (u16, u8)> {
        let handle = word(body, 0).ok_or((0, error::INVALID_PDU))?;
        self.put(handle, &body[2..], answered, io)
            .map_err(|code| (handle, code))
    }

    fn put(
        &mut self,
        handle: u16,
        value: &[u8],
        answered: bool,
        io: &mut dyn Io,
    ) -> Result<(), u8> {
        let attribute = self.at(handle).ok_or(error::INVALID_HANDLE)?;
        match &attribute.kind {
            Kind::Value { place, .. } => io.write(place, value, answered),
            Kind::Configuration { value: of, place } => {
                let wanted = word(value, 0).ok_or(error::INVALID_LENGTH)?;
                let before = self.configured.get(&handle).copied().unwrap_or(0);
                if (wanted != 0) != (before != 0) {
                    io.tell(*of, place, wanted != 0)?;
                }
                self.configured.insert(handle, wanted);
                Ok(())
            }
            _ => Err(error::WRITE_NOT_PERMITTED),
        }
    }

    fn prepare(&mut self, body: &[u8]) -> Result<Vec<u8>, (u16, u8)> {
        let (handle, offset) = word(body, 0)
            .zip(word(body, 2))
            .ok_or((0, error::INVALID_PDU))?;
        if self.at(handle).is_none() {
            return Err((handle, error::INVALID_HANDLE));
        }
        let queued: usize = self.prepared.iter().map(|(_, _, part)| part.len()).sum();
        // Prepare queue full.
        if queued + body.len() - 4 > 4 * MAX_VALUE {
            return Err((handle, 0x09));
        }
        self.prepared.push((handle, offset, body[4..].to_vec()));
        Ok([&[0x17], body].concat())
    }

    fn execute(&mut self, body: &[u8], io: &mut dyn Io) -> Result<Vec<u8>, (u16, u8)> {
        let parts = std::mem::take(&mut self.prepared);
        if body.first() == Some(&1) {
            let mut values: Vec<(u16, Vec<u8>)> = Vec::new();
            for (handle, offset, part) in parts {
                let offset = usize::from(offset);
                let index = values.iter().position(|(of, _)| *of == handle);
                let index = index.unwrap_or_else(|| {
                    values.push((handle, Vec::new()));
                    values.len() - 1
                });
                let value = &mut values[index].1;
                if offset > value.len() {
                    return Err((handle, error::INVALID_OFFSET));
                }
                value.truncate(offset);
                value.extend(part);
                if value.len() > MAX_VALUE {
                    return Err((handle, error::INVALID_LENGTH));
                }
            }
            for (handle, value) in values {
                self.put(handle, &value, true, io)
                    .map_err(|code| (handle, code))?;
            }
        }
        Ok(vec![0x19])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        values: HashMap<String, Vec<u8>>,
        told: Vec<(u16, bool)>,
        reads: usize,
    }

    impl Io for Fake {
        fn read(&mut self, place: &Place) -> Result<Vec<u8>, u8> {
            self.reads += 1;
            match place {
                Place::Bus(path) => self
                    .values
                    .get(path)
                    .cloned()
                    .ok_or(error::READ_NOT_PERMITTED),
                Place::Battery => Ok(vec![87]),
                Place::Name => Ok(b"Uhr".to_vec()),
            }
        }
        fn write(&mut self, place: &Place, value: &[u8], _answered: bool) -> Result<(), u8> {
            let Place::Bus(path) = place else {
                return Err(error::WRITE_NOT_PERMITTED);
            };
            self.values.insert(path.clone(), value.to_vec());
            Ok(())
        }
        fn tell(&mut self, handle: u16, _place: &Place, on: bool) -> Result<(), u8> {
            self.told.push((handle, on));
            Ok(())
        }
    }

    const LONG: &str = "6e400001-b5a3-f393-e0a9-e50e24dcca9e";

    fn server() -> Server {
        let one = |handle, uuid, properties, path: &str, descriptors| Characteristic {
            handle,
            uuid,
            properties,
            place: Place::Bus(path.into()),
            descriptors,
        };
        Server::new(
            vec![
                Service {
                    handle: 0x20,
                    uuid: Uuid::parse(LONG).unwrap(),
                    characteristics: vec![
                        one(0x21, Uuid::parse(LONG).unwrap(), 0x0c, "tx", Vec::new()),
                        one(
                            0x23,
                            Uuid::short(0x2a37),
                            0x10,
                            "rx",
                            vec![Descriptor {
                                handle: 0x25,
                                uuid: Uuid::short(0x2902),
                                place: Place::Bus("cfg".into()),
                            }],
                        ),
                    ],
                },
                Service {
                    handle: 0x0a,
                    uuid: Uuid::short(0x180d),
                    characteristics: vec![one(0x0b, Uuid::short(0x2a38), 0x12, "loc", Vec::new())],
                },
                Service {
                    handle: 0x10,
                    uuid: Uuid::short(0x180f),
                    characteristics: vec![Characteristic {
                        place: Place::Battery,
                        ..one(0x11, Uuid::short(0x2a19), 0x02, "", Vec::new())
                    }],
                },
            ],
            100,
        )
    }

    #[test]
    fn uuids_have_a_short_and_a_long_form() {
        let battery = Uuid::parse("0000180f-0000-1000-8000-00805f9b34fb").unwrap();
        assert_eq!(battery, Uuid::short(0x180f));
        assert_eq!(battery.wire(), [0x0f, 0x18]);
        let long = Uuid::parse(LONG).unwrap();
        assert_eq!(long.as_short(), None);
        assert_eq!(long.wire()[0], 0x9e);
        assert_eq!(Uuid::from_wire(&long.wire()), Some(long));
        assert_eq!(Uuid::parse("180f"), None);
    }

    #[test]
    fn services_are_found_in_order_and_by_length() {
        let (mut server, mut io) = (server(), Fake::default());
        let ask = [0x10, 1, 0, 0xff, 0xff, 0x00, 0x28];
        assert_eq!(
            server.answer(&ask, &mut io).unwrap(),
            [
                0x11, 6, 0x0a, 0, 0x0f, 0, 0x0d, 0x18, 0x10, 0, 0x1f, 0, 0x0f, 0x18
            ]
        );
        // The long one comes alone, at the next question.
        let answer = server
            .answer(&[0x10, 0x20, 0, 0xff, 0xff, 0x00, 0x28], &mut io)
            .unwrap();
        assert_eq!(answer[..6], [0x11, 20, 0x20, 0, 0xff, 0xff]);
        assert_eq!(
            server.answer(&[0x10, 0x21, 0, 0xff, 0xff, 0x00, 0x28], &mut io),
            Some(vec![0x01, 0x10, 0x21, 0, error::NOT_FOUND])
        );
        assert_eq!(
            server.answer(&[0x06, 1, 0, 0xff, 0xff, 0x00, 0x28, 0x0f, 0x18], &mut io),
            Some(vec![0x07, 0x10, 0, 0x1f, 0])
        );
    }

    #[test]
    fn characteristics_and_descriptors_have_the_airs_handles() {
        let (mut server, mut io) = (server(), Fake::default());
        assert_eq!(
            server.answer(&[0x08, 0x0a, 0, 0x0f, 0, 0x03, 0x28], &mut io),
            Some(vec![0x09, 7, 0x0b, 0, 0x12, 0x0c, 0, 0x38, 0x2a])
        );
        // The heart rate's own descriptor, and one made up for the sensor
        // location, which tells of changes but shows none.
        assert_eq!(
            server.answer(&[0x04, 0x25, 0, 0xff, 0xff], &mut io),
            Some(vec![0x05, 1, 0x25, 0, 0x02, 0x29])
        );
        assert_eq!(
            server.answer(&[0x04, 0x0d, 0, 0x0f, 0], &mut io),
            Some(vec![0x05, 1, 0x0d, 0, 0x02, 0x29])
        );
    }

    #[test]
    fn long_values_are_read_once_and_in_parts() {
        let (mut server, mut io) = (server(), Fake::default());
        io.values.insert("loc".into(), (0..60).collect());
        let first = server.answer(&[0x0a, 0x0c, 0], &mut io).unwrap();
        assert_eq!(first.len(), 23);
        let second = server.answer(&[0x0c, 0x0c, 0, 22, 0], &mut io).unwrap();
        assert_eq!((second[0], second[1], second.len()), (0x0d, 22, 23));
        let last = server.answer(&[0x0c, 0x0c, 0, 44, 0], &mut io).unwrap();
        assert_eq!((last[1], last.len()), (44, 17));
        assert_eq!(io.reads, 1);
        assert_eq!(
            server.answer(&[0x0c, 0x0c, 0, 61, 0], &mut io),
            Some(vec![0x01, 0x0c, 0x0c, 0, error::INVALID_OFFSET])
        );
        // Android asks for 517; the link of the host takes 100.
        assert_eq!(
            server.answer(&[0x02, 5, 2], &mut io),
            Some(vec![0x03, 100, 0])
        );
        assert_eq!(server.answer(&[0x0a, 0x0c, 0], &mut io).unwrap().len(), 61);
    }

    #[test]
    fn values_are_written_and_told() {
        let (mut server, mut io) = (server(), Fake::default());
        assert_eq!(
            server.answer(&[0x12, 0x22, 0, 1, 2], &mut io),
            Some(vec![0x13])
        );
        assert_eq!(io.values["tx"], [1, 2]);
        assert_eq!(server.answer(&[0x52, 0x22, 0, 3], &mut io), None);
        assert_eq!(io.values["tx"], [3]);
        assert_eq!(
            server.answer(&[0x12, 0x25, 0, 1, 0], &mut io),
            Some(vec![0x13])
        );
        assert_eq!(
            server.answer(&[0x12, 0x25, 0, 1, 0], &mut io),
            Some(vec![0x13])
        );
        assert_eq!(
            server.answer(&[0x0a, 0x25, 0], &mut io),
            Some(vec![0x0b, 1, 0])
        );
        assert_eq!(
            server.answer(&[0x12, 0x25, 0, 0, 0], &mut io),
            Some(vec![0x13])
        );
        assert_eq!(io.told, [(0x24, true), (0x24, false)]);
        // A long write in two parts.
        assert_eq!(
            server.answer(&[0x16, 0x22, 0, 0, 0, 7, 8], &mut io),
            Some(vec![0x17, 0x22, 0, 0, 0, 7, 8])
        );
        server.answer(&[0x16, 0x22, 0, 2, 0, 9], &mut io);
        assert_eq!(server.answer(&[0x18, 1], &mut io), Some(vec![0x19]));
        assert_eq!(io.values["tx"], [7, 8, 9]);
        server.answer(&[0x16, 0x22, 0, 0, 0, 0xee], &mut io);
        server.answer(&[0x18, 0], &mut io);
        assert_eq!(io.values["tx"], [7, 8, 9]);
    }

    #[test]
    fn nonsense_is_refused_not_followed() {
        let (mut server, mut io) = (server(), Fake::default());
        for (ask, code) in [
            (&[0x0a, 0x99, 0][..], error::INVALID_HANDLE),
            (&[0x0a], error::INVALID_PDU),
            (&[0x04, 0, 0, 5, 0], error::INVALID_HANDLE),
            (&[0x04, 9, 0, 5, 0], error::INVALID_HANDLE),
            (&[0x12, 0x0b, 0, 1], error::WRITE_NOT_PERMITTED),
            (&[0x12, 0x25, 0, 1], error::INVALID_LENGTH),
            (&[0x0e, 1, 0, 2, 0], error::REQUEST_NOT_SUPPORTED),
            (&[0x3f], error::REQUEST_NOT_SUPPORTED),
            (&[0x10, 1, 0, 0xff, 0xff], error::NOT_FOUND),
            (&[0x08, 1, 0, 0xff, 0xff, 1], error::INVALID_PDU),
            (&[0x06, 1, 0, 0xff, 0xff], error::NOT_FOUND),
            (&[0x16, 0x22, 0, 0], error::INVALID_PDU),
        ] {
            let answer = server.answer(ask, &mut io).unwrap();
            assert_eq!(
                (answer[0], answer[1], answer[4]),
                (0x01, ask[0], code),
                "{ask:02x?}"
            );
        }
        assert_eq!(server.answer(&[], &mut io), None);
        assert_eq!(server.answer(&[0x1e], &mut io), None);
        assert_eq!(server.answer(&[0x52, 0x99], &mut io), None);
        // Every short packet of every kind, without a panic.
        for request in 0..=255u8 {
            for length in 0..9 {
                for fill in [0u8, 1, 0x22, 0xff] {
                    let mut ask = vec![request];
                    ask.extend(std::iter::repeat_n(fill, length));
                    server.answer(&ask, &mut io);
                }
            }
        }
    }
}
