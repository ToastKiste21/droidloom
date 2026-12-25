//! Android consumer IR AIDL V1 service for Droidloom.
//!
//! Signals go to the host user's device broker, which sends them on the
//! host's infrared transmitter. The supervisor declares Android's
//! `android.hardware.consumerir` feature only on a host that has one; the
//! service registers on every host, as Android does not start without it
//! where the feature is declared.

#![forbid(unsafe_code)]

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use android_hardware_ir::aidl::android::hardware::ir::{
    ConsumerIrFreqRange::ConsumerIrFreqRange,
    IConsumerIr::{BnConsumerIr, IConsumerIr},
};
use binder::{BinderFeatures, ExceptionCode, Interface, ProcessState, Status};
use droidloom_denial_ipc::SeqPacket;
use droidloom_device_protocol::{MAX_RECORD, MAX_TIMES, Message};

const SERVICE_NAME: &str = "android.hardware.ir.IConsumerIr/default";
/// The supervisor binds the broker's infrared socket here.
const SOCKET: &str = "/dev/socket/droidloom/infrared";
/// The carriers of household remote controls.
const MIN_HZ: i32 = 20_000;
const MAX_HZ: i32 = 60_000;

fn connect() -> Option<SeqPacket> {
    let socket = SeqPacket::connect(SOCKET).ok()?;
    // Android's signals last at most two seconds.
    socket.set_io_timeout(Duration::from_secs(5)).ok()?;
    Some(socket)
}

/// Sends the record and waits for the broker's answer: whether the host sent
/// the signal, or `None` when the connection is gone.
fn ask(socket: &SeqPacket, record: &[u8]) -> Option<bool> {
    let mut bytes = vec![0; MAX_RECORD];
    socket.send_record(record, &[]).ok()?;
    let reply = socket.receive_record_into(&mut bytes).ok()?;
    match Message::decode(reply.bytes) {
        Ok(Message::InfraredSent { sent }) => Some(sent),
        _ => None,
    }
}

/// The connection to the broker, made again when the broker restarted.
struct Transmitter(Mutex<Option<SeqPacket>>);

impl Interface for Transmitter {}

impl IConsumerIr for Transmitter {
    fn getCarrierFreqs(&self) -> binder::Result<Vec<ConsumerIrFreqRange>> {
        Ok(vec![ConsumerIrFreqRange {
            minHz: MIN_HZ,
            maxHz: MAX_HZ,
        }])
    }

    fn transmit(&self, carrier_hz: i32, pattern: &[i32]) -> binder::Result<()> {
        if !(MIN_HZ..=MAX_HZ).contains(&carrier_hz) {
            return Err(Status::new_exception(
                ExceptionCode::UNSUPPORTED_OPERATION,
                None,
            ));
        }
        let times: Option<Vec<u32>> = pattern
            .iter()
            .map(|time| u32::try_from(*time).ok().filter(|time| *time > 0))
            .collect();
        let Some(times) = times.filter(|times| (1..=MAX_TIMES).contains(&times.len())) else {
            return Err(Status::new_exception(ExceptionCode::ILLEGAL_ARGUMENT, None));
        };
        let record = Message::InfraredSend {
            carrier: carrier_hz.unsigned_abs(),
            pattern: times,
        }
        .encode();

        let mut socket = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = socket.is_some();
        if !kept {
            *socket = connect();
        }
        let mut sent = socket.as_ref().and_then(|socket| ask(socket, &record));
        if sent.is_none() && kept {
            *socket = connect();
            sent = socket.as_ref().and_then(|socket| ask(socket, &record));
        }
        if sent.is_none() {
            *socket = None;
        }
        // An app cannot do anything about it, and Android passes no reason on.
        if sent != Some(true) {
            eprintln!("droidloom infrared: the host did not send a signal");
        }
        Ok(())
    }
}

fn main() {
    let service =
        BnConsumerIr::new_binder(Transmitter(Mutex::new(None)), BinderFeatures::default());
    ProcessState::start_thread_pool();
    binder::add_service(SERVICE_NAME, service.as_binder())
        .expect("register the consumer IR service");
    ProcessState::join_thread_pool();
}
