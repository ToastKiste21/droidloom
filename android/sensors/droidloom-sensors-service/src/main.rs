//! Android sensors AIDL V3 service for Droidloom.
//!
//! The host user's device broker reads the phone's motion sensors; this
//! service lists what it has and hands its readings to Android's sensor
//! service. A session with the broker lasts while Android runs a sensor:
//! with none, neither side does anything. Android computes gravity, linear
//! acceleration and the rotation vectors from the three motion sensors itself.
//!
//! Readings have no hardware queue behind them, so nothing is batched and a
//! flush is complete at once. No sensor wakes the phone. The service
//! registers even without a broker, because Android waits for a HAL its
//! manifest declares; its list is empty then.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use android_hardware_common_fmq::aidl::android::hardware::common::fmq::{
    MQDescriptor::MQDescriptor, SynchronizedReadWrite::SynchronizedReadWrite,
};
use android_hardware_sensors::aidl::android::hardware::sensors::{
    Event::{
        Event,
        EventPayload::{
            EventPayload,
            MetaData::{MetaData, MetaDataEventType::MetaDataEventType},
            Vec3::Vec3,
        },
    },
    ISensors::{
        self, BnSensors, OperationMode::OperationMode, RateLevel::RateLevel,
        SharedMemInfo::SharedMemInfo,
    },
    ISensorsCallback::ISensorsCallback,
    SensorInfo::{self, SensorInfo as Info},
    SensorStatus::SensorStatus,
    SensorType::SensorType,
};
use binder::{BinderFeatures, ExceptionCode, Interface, ProcessState, Status, Strong, WriteTo};
use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{MAX_RECORD, Message, Motion, Sample, Sensor};
use droidloom_sensors::{Part, Writer};

const SERVICE_NAME: &str = "android.hardware.sensors.ISensors/default";
/// The supervisor binds the broker's sensor socket here.
const SOCKET: &str = "/dev/socket/droidloom/sensors";
/// How long the broker may take to list its sensors.
const LIST_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a session waits before it asks for a broker again.
const RETRY: Duration = Duration::from_secs(2);
/// Slowest rate Android may ask for, which the broker runs too.
const MAX_DELAY_US: i32 = 1_000_000;

fn unsupported<T>() -> binder::Result<T> {
    Err(Status::new_exception(
        ExceptionCode::UNSUPPORTED_OPERATION,
        None,
    ))
}

fn bad_value<T>() -> binder::Result<T> {
    Err(Status::new_service_specific_error(
        ISensors::ERROR_BAD_VALUE,
        None,
    ))
}

/// The writer end of Android's event queue.
fn event_queue(queue: &MQDescriptor<Event, SynchronizedReadWrite>) -> io::Result<Writer> {
    let wrong = || io::Error::other("a queue that points outside itself");
    let parts = queue
        .grantors
        .iter()
        .map(|part| {
            let fd = usize::try_from(part.fdIndex)
                .ok()
                .and_then(|index| queue.handle.fds.get(index))?;
            Some(Part {
                fd: fd.as_ref().as_fd(),
                offset: usize::try_from(part.offset).ok()?,
                length: usize::try_from(part.extent).ok()?,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(wrong)?;
    if usize::try_from(queue.quantum) != Ok(size_of::<Event>()) {
        return Err(io::Error::other("a queue of other records"));
    }
    Writer::new(&parts, size_of::<Event>())
}

/// Queues all of `events`, or none when Android is that far behind.
fn write(queue: &mut Writer, events: &[Event]) {
    // Zeroed, so that no padding is left unset.
    let mut bytes = vec![0; size_of_val(events)];
    for (event, record) in events
        .iter()
        .zip(bytes.chunks_exact_mut(size_of::<Event>()))
    {
        let mut slot = MaybeUninit::<Event>::zeroed();
        // SAFETY: the slot is an event's room, aligned as one; write_to
        // leaves only padding as it was, which is zero, so every byte is set.
        // An event is a fixed-size parcelable without pointers.
        unsafe {
            event.write_to(slot.as_mut_ptr());
            std::ptr::copy_nonoverlapping(
                slot.as_ptr().cast::<u8>(),
                record.as_mut_ptr(),
                record.len(),
            );
        }
    }
    // A flag of one bit.
    #[allow(clippy::cast_sign_loss)]
    queue.write(
        &bytes,
        ISensors::EVENT_QUEUE_FLAG_BITS_READ_AND_PROCESS as u32,
    );
}

fn sensor_type(kind: Motion) -> SensorType {
    match kind {
        Motion::Accelerometer => SensorType::ACCELEROMETER,
        Motion::Gyroscope => SensorType::GYROSCOPE,
        Motion::Magnetometer => SensorType::MAGNETIC_FIELD,
        Motion::Light => SensorType::LIGHT,
        Motion::Steps => SensorType::STEP_COUNTER,
    }
}

/// Whether Android hears of changes only.
fn on_change(kind: Motion) -> bool {
    matches!(kind, Motion::Light | Motion::Steps)
}

/// Android's handle for a sensor: 1 to 5, whichever the host has.
fn handle(kind: Motion) -> i32 {
    kind as i32 + 1
}

fn motion(handle: i32) -> Option<Motion> {
    Motion::ALL
        .get(usize::try_from(handle).ok()?.checked_sub(1)?)
        .copied()
}

fn info(sensor: &Sensor) -> Info {
    Info {
        sensorHandle: handle(sensor.kind),
        name: sensor.name.clone(),
        vendor: "Droidloom host".into(),
        version: 1,
        r#type: sensor_type(sensor.kind),
        // Empty for Android's own types.
        typeAsString: String::new(),
        maxRange: sensor.max_range,
        resolution: sensor.resolution,
        // Typical draws in mA, for Android's battery statistics only.
        power: match sensor.kind {
            Motion::Accelerometer => 0.2,
            Motion::Gyroscope => 0.6,
            Motion::Magnetometer => 1.0,
            Motion::Light => 0.2,
            Motion::Steps => 0.1,
        },
        minDelayUs: i32::try_from(sensor.min_period_us).unwrap_or(MAX_DELAY_US),
        fifoReservedEventCount: 0,
        fifoMaxEventCount: 0,
        requiredPermission: if sensor.kind == Motion::Steps {
            "android.permission.ACTIVITY_RECOGNITION".into()
        } else {
            String::new()
        },
        maxDelayUs: MAX_DELAY_US.max(i32::try_from(sensor.min_period_us).unwrap_or(0)),
        flags: if on_change(sensor.kind) {
            SensorInfo::SENSOR_FLAG_BITS_ON_CHANGE_MODE
        } else {
            SensorInfo::SENSOR_FLAG_BITS_CONTINUOUS_MODE
        },
    }
}

fn event(sample: &Sample) -> Event {
    Event {
        timestamp: sample.time_ns,
        sensorHandle: handle(sample.kind),
        sensorType: sensor_type(sample.kind),
        payload: match sample.kind {
            Motion::Light => EventPayload::Scalar(sample.value[0]),
            // The broker counts whole steps, far below i64's end.
            #[allow(clippy::cast_possible_truncation)]
            Motion::Steps => EventPayload::StepCount(sample.value[0] as i64),
            _ => EventPayload::Vec3(Vec3 {
                x: sample.value[0],
                y: sample.value[1],
                z: sample.value[2],
                status: match sample.accuracy {
                    0 => SensorStatus::UNRELIABLE,
                    1 => SensorStatus::ACCURACY_LOW,
                    2 => SensorStatus::ACCURACY_MEDIUM,
                    _ => SensorStatus::ACCURACY_HIGH,
                },
            }),
        },
    }
}

fn flushed(handle: i32) -> Event {
    Event {
        timestamp: 0,
        sensorHandle: handle,
        sensorType: SensorType::META_DATA,
        payload: EventPayload::Meta(MetaData {
            what: MetaDataEventType::META_DATA_FLUSH_COMPLETE,
        }),
    }
}

#[derive(Default)]
struct State {
    events: Option<Writer>,
    /// What the broker has, once it said so.
    sensors: Vec<Sensor>,
    /// Requested periods, µs.
    periods: [u32; Motion::COUNT],
    active: [bool; Motion::COUNT],
    /// The session's socket, while one is up.
    link: Option<Arc<SeqPacket>>,
    /// A session's thread runs.
    session: bool,
}

impl State {
    fn has(&self, handle: i32) -> Option<Motion> {
        motion(handle).filter(|kind| self.sensors.iter().any(|sensor| sensor.kind == *kind))
    }

    /// The rates Android wants now.
    fn rates(&self) -> [u32; Motion::COUNT] {
        Motion::ALL.map(|kind| {
            let index = kind.index();
            if self.active[index] {
                // Zero would be off: as fast as it goes.
                self.periods[index].max(1)
            } else {
                0
            }
        })
    }

    fn wanted(&self) -> bool {
        self.active.contains(&true)
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn receive(socket: &SeqPacket, bytes: &mut [u8]) -> io::Result<Message> {
    loop {
        match socket.receive_record_into(bytes) {
            Ok(record) => return Message::decode(record.bytes).map_err(io::Error::other),
            Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
}

/// Asks the broker for the host's sensors.
fn sensors() -> io::Result<Vec<Sensor>> {
    let socket = SeqPacket::connect(SOCKET).map_err(io::Error::other)?;
    socket
        .set_io_timeout(LIST_TIMEOUT)
        .map_err(io::Error::other)?;
    socket
        .send_record(&Message::SensorsQuery.encode(), &[])
        .map_err(io::Error::other)?;
    match receive(&socket, &mut vec![0; MAX_RECORD])? {
        Message::SensorsList(sensors) => Ok(sensors),
        _ => Err(io::Error::other("no list of sensors")),
    }
}

/// Runs one connection. True when Android stopped every sensor and wants one
/// again already, false when it wants none, which ends the session.
fn stream(state: &Shared) -> io::Result<bool> {
    let ended = |state: &mut State| {
        state.session = state.wanted();
        state.session
    };
    if !ended(&mut lock(state)) {
        return Ok(false);
    }
    let socket = Arc::new(SeqPacket::connect(SOCKET).map_err(io::Error::other)?);
    {
        let mut state = lock(state);
        if !ended(&mut state) {
            return Ok(false);
        }
        socket
            .send_record(&Message::SensorsRates(state.rates()).encode(), &[])
            .map_err(io::Error::other)?;
        state.link = Some(Arc::clone(&socket));
    }
    let mut bytes = vec![0; MAX_RECORD];
    let error = loop {
        match receive(&socket, &mut bytes) {
            Ok(Message::SensorsSamples(samples)) => {
                let mut state = lock(state);
                let events: Vec<Event> = samples
                    .iter()
                    .filter(|sample| state.active[sample.kind.index()])
                    .map(event)
                    .collect();
                if let Some(queue) = state.events.as_mut().filter(|_| !events.is_empty()) {
                    write(queue, &events);
                }
            }
            Ok(_) => {}
            Err(error) => break error,
        }
    };
    let mut state = lock(state);
    // `tell` takes the link when it ends the session.
    if state.link.take().is_some() && state.wanted() {
        return Err(error);
    }
    Ok(ended(&mut state))
}

/// Keeps a session with the broker until Android wants no sensor.
fn session(state: &Shared) {
    let mut said = false;
    loop {
        match stream(state) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                if !said {
                    eprintln!("droidloom sensors: broker left: {error}");
                }
                said = true;
                std::thread::sleep(RETRY);
            }
        }
    }
}

/// Tells the broker the rates Android wants now, in a session begun if needed.
fn tell(shared: &Shared, state: &mut State) {
    if let Some(link) = &state.link {
        // All zero ends the session on both sides. A broker that is gone
        // shows in the session's thread, which asks a new one.
        let _ = link.send_record(&Message::SensorsRates(state.rates()).encode(), &[]);
        if !state.wanted() {
            state.link = None;
        }
    } else if state.wanted() && !state.session {
        let shared = Arc::clone(shared);
        state.session = std::thread::Builder::new()
            .name("session".into())
            .spawn(move || session(&shared))
            .is_ok();
    }
}

struct Sensors {
    state: Shared,
}

impl Interface for Sensors {}

impl ISensors::ISensors for Sensors {
    fn initialize(
        &self,
        event_queue: &MQDescriptor<Event, SynchronizedReadWrite>,
        _wake_lock_queue: &MQDescriptor<i32, SynchronizedReadWrite>,
        _callback: &Strong<dyn ISensorsCallback>,
    ) -> binder::Result<()> {
        let events = match self::event_queue(event_queue) {
            Ok(events) => events,
            Err(error) => {
                eprintln!("droidloom sensors: Android's event queue: {error}");
                return bad_value();
            }
        };
        let mut state = lock(&self.state);
        // A new sensor service starts with every sensor off.
        state.active = [false; Motion::COUNT];
        tell(&self.state, &mut state);
        state.events = Some(events);
        Ok(())
    }

    fn getSensorsList(&self) -> binder::Result<Vec<Info>> {
        if lock(&self.state).sensors.is_empty() {
            match sensors() {
                Ok(sensors) => lock(&self.state).sensors = sensors,
                Err(error) => eprintln!("droidloom sensors: no list from the broker: {error}"),
            }
        }
        Ok(lock(&self.state).sensors.iter().map(info).collect())
    }

    fn setOperationMode(&self, mode: OperationMode) -> binder::Result<()> {
        if mode == OperationMode::NORMAL {
            Ok(())
        } else {
            unsupported()
        }
    }

    fn activate(&self, handle: i32, enabled: bool) -> binder::Result<()> {
        let mut state = lock(&self.state);
        let Some(kind) = state.has(handle) else {
            return bad_value();
        };
        if state.active[kind.index()] != enabled {
            state.active[kind.index()] = enabled;
            tell(&self.state, &mut state);
        }
        Ok(())
    }

    fn batch(
        &self,
        handle: i32,
        sampling_period_ns: i64,
        _max_report_latency_ns: i64,
    ) -> binder::Result<()> {
        let mut state = lock(&self.state);
        let Some(kind) = state.has(handle) else {
            return bad_value();
        };
        let period = u32::try_from(sampling_period_ns.max(0) / 1000).unwrap_or(u32::MAX);
        let index = kind.index();
        if state.periods[index] != period {
            state.periods[index] = period;
            if state.active[index] {
                tell(&self.state, &mut state);
            }
        }
        Ok(())
    }

    fn flush(&self, handle: i32) -> binder::Result<()> {
        let mut state = lock(&self.state);
        if !state
            .has(handle)
            .is_some_and(|kind| state.active[kind.index()])
        {
            return bad_value();
        }
        if let Some(queue) = &mut state.events {
            write(queue, &[flushed(handle)]);
        }
        Ok(())
    }

    fn injectSensorData(&self, _event: &Event) -> binder::Result<()> {
        unsupported()
    }

    fn registerDirectChannel(&self, _memory: &SharedMemInfo) -> binder::Result<i32> {
        unsupported()
    }

    fn unregisterDirectChannel(&self, _channel: i32) -> binder::Result<()> {
        unsupported()
    }

    fn configDirectReport(
        &self,
        _sensor: i32,
        _channel: i32,
        _rate: RateLevel,
    ) -> binder::Result<i32> {
        unsupported()
    }
}

fn main() {
    let sensors = BnSensors::new_binder(
        Sensors {
            state: Shared::default(),
        },
        BinderFeatures::default(),
    );
    ProcessState::start_thread_pool();
    binder::add_service(SERVICE_NAME, sensors.as_binder()).expect("register the sensors HAL");
    ProcessState::join_thread_pool();
}
