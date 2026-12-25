//! Android Bluetooth HCI AIDL V1 service for Droidloom.
//!
//! The controller Android's stack talks to is the host user's device broker,
//! which turns what it is asked into BlueZ's searches and connections. This
//! service only carries HCI packets between the two. The broker is asked when
//! Android switches Bluetooth on, and its connection ends when Android
//! switches it off; until then nothing runs.

#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use android_hardware_bluetooth::aidl::android::hardware::bluetooth::{
    IBluetoothHci::{BnBluetoothHci, IBluetoothHci},
    IBluetoothHciCallbacks::IBluetoothHciCallbacks,
    Status::Status,
};
use binder::{BinderFeatures, Interface, ProcessState, Strong};
use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{MAX_RECORD, Message};

const SERVICE_NAME: &str = "android.hardware.bluetooth.IBluetoothHci/default";
/// The supervisor binds the broker's Bluetooth socket here.
const SOCKET: &str = "/dev/socket/droidloom/bluetooth";
/// How long the broker may take to answer the first record or to take one.
const TIMEOUT: Duration = Duration::from_secs(4);

const COMMAND: u8 = 1;
const ACL: u8 = 2;
const EVENT: u8 = 4;
/// HCI Hardware Error: the stack starts itself again.
const HARDWARE_ERROR: [u8; 3] = [0x10, 1, 0x42];

type Callbacks = Strong<dyn IBluetoothHciCallbacks>;

#[derive(Default)]
struct State {
    broker: Option<Arc<SeqPacket>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn connect() -> Option<SeqPacket> {
    let broker = SeqPacket::connect(SOCKET).ok()?;
    broker.set_io_timeout(TIMEOUT).ok()?;
    broker
        .send_record(&Message::BluetoothOpen.encode(), &[])
        .ok()?;
    let mut bytes = vec![0; MAX_RECORD];
    let ready = broker.receive_record_into(&mut bytes).ok()?;
    if Message::decode(ready.bytes) != Ok(Message::BluetoothReady) {
        return None;
    }
    Some(broker)
}

/// Hands the broker's packets to Android until the connection ends.
fn receive(state: &Mutex<State>, broker: &Arc<SeqPacket>, callbacks: &Callbacks) {
    let mut bytes = vec![0; MAX_RECORD];
    loop {
        // As long as it takes: the timeout is for a record on its way.
        if broker.wait_readable().is_err() {
            break;
        }
        let message = match broker.receive_record_into(&mut bytes) {
            Ok(record) => Message::decode(record.bytes),
            Err(IpcError::Io(error)) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        // Android's stack that is gone is noticed by its death: `close`
        // comes with the next one's `initialize` at the latest.
        let _ = match message {
            Ok(Message::BluetoothPacket { kind: EVENT, data }) => callbacks.hciEventReceived(&data),
            Ok(Message::BluetoothPacket { kind: ACL, data }) => callbacks.aclDataReceived(&data),
            _ => Ok(()),
        };
    }
    let mut state = lock(state);
    // Not closed by Android: the broker went away under it.
    if state
        .broker
        .as_ref()
        .is_some_and(|now| Arc::ptr_eq(now, broker))
    {
        state.broker = None;
        drop(state);
        eprintln!("droidloom bluetooth: the broker left");
        let _ = callbacks.hciEventReceived(&HARDWARE_ERROR);
    }
}

struct Hci {
    state: Arc<Mutex<State>>,
}

impl Hci {
    fn send(&self, kind: u8, data: &[u8]) {
        let broker = lock(&self.state).broker.clone();
        if let Some(broker) = broker {
            let packet = Message::BluetoothPacket {
                kind,
                data: data.to_vec(),
            };
            // A broker that is gone shows in the receiving thread.
            let _ = broker.send_record(&packet.encode(), &[]);
        }
    }

    fn end(&self) {
        if let Some(broker) = lock(&self.state).broker.take() {
            // The receiving thread holds the socket as well: say goodbye by
            // a record the broker answers by closing.
            let _ = broker.send_record(&Message::BluetoothOpen.encode(), &[]);
        }
    }
}

impl Interface for Hci {}

impl IBluetoothHci for Hci {
    fn initialize(&self, callbacks: &Callbacks) -> binder::Result<()> {
        // A stack that died without closing.
        self.end();
        let Some(broker) = connect().map(Arc::new) else {
            eprintln!("droidloom bluetooth: no answer from the broker");
            return callbacks.initializationComplete(Status::UNABLE_TO_OPEN_INTERFACE);
        };
        lock(&self.state).broker = Some(Arc::clone(&broker));
        let (state, theirs) = (Arc::clone(&self.state), callbacks.clone());
        let receiver = thread::Builder::new()
            .name("broker".into())
            .spawn(move || receive(&state, &broker, &theirs));
        if receiver.is_err() {
            self.end();
            return callbacks.initializationComplete(Status::UNKNOWN);
        }
        callbacks.initializationComplete(Status::SUCCESS)
    }

    fn close(&self) -> binder::Result<()> {
        self.end();
        Ok(())
    }

    fn sendHciCommand(&self, command: &[u8]) -> binder::Result<()> {
        self.send(COMMAND, command);
        Ok(())
    }

    fn sendAclData(&self, data: &[u8]) -> binder::Result<()> {
        self.send(ACL, data);
        Ok(())
    }

    // No link of either kind exists.
    fn sendScoData(&self, _data: &[u8]) -> binder::Result<()> {
        Ok(())
    }

    fn sendIsoData(&self, _data: &[u8]) -> binder::Result<()> {
        Ok(())
    }
}

fn main() {
    let hci = BnBluetoothHci::new_binder(
        Hci {
            state: Arc::default(),
        },
        BinderFeatures::default(),
    );
    ProcessState::start_thread_pool();
    binder::add_service(SERVICE_NAME, hci.as_binder()).expect("register the Bluetooth HAL");
    ProcessState::join_thread_pool();
}
