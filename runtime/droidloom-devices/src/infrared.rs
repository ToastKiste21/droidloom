//! Android's infrared signals on the host's transmitter.
//!
//! Android's consumer IR service sends a carrier and a pattern of light and
//! dark times. The broker writes them to the first LIRC device that can send,
//! which the user may open; no device node enters Android. The kernel takes
//! one second and 1023 times in one write: a longer pattern is cut at its
//! long pauses, which the broker waits itself.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use droidloom_denial_ipc::{IpcError, SeqPacket};
use droidloom_device_protocol::{MAX_RECORD, Message};

const LIRC_GET_FEATURES: u32 = 0x8004_6900;
const LIRC_SET_SEND_CARRIER: u32 = 0x4004_6913;
const LIRC_CAN_SEND_PULSE: u32 = 2;
/// How many LIRC devices are looked at.
const DEVICES: u32 = 8;
/// Longest signal and most times the kernel takes in one write.
const MAX_WRITE_US: u64 = 1_000_000;
const MAX_WRITE_TIMES: usize = 1023;
/// A pause this long lies between the frames of a signal, not inside one.
const FRAME_PAUSE_US: u32 = 8_000;

fn control(file: &File, request: u32, value: &mut u32) -> io::Result<()> {
    // SAFETY: both requests take a pointer to one u32 that outlives the call.
    if unsafe { libc::ioctl(file.as_raw_fd(), request as _, value) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn transmitter() -> io::Result<File> {
    let mut refused = io::Error::from(io::ErrorKind::NotFound);
    for number in 0..DEVICES {
        let device = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/lirc{number}"))
        {
            Ok(device) => device,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                refused = error;
                continue;
            }
        };
        let mut features = 0;
        if control(&device, LIRC_GET_FEATURES, &mut features).is_ok()
            && features & LIRC_CAN_SEND_PULSE != 0
        {
            return Ok(device);
        }
    }
    Err(refused)
}

/// The writes a pattern takes, each with the pause after it in microseconds;
/// `None` when a frame alone is more than the kernel takes.
fn writes(pattern: &[u32]) -> Option<Vec<(&[u32], u32)>> {
    let fits = |times: &[u32]| {
        times.len() <= MAX_WRITE_TIMES
            && times.iter().map(|time| u64::from(*time)).sum::<u64>() <= MAX_WRITE_US
    };
    // Every write ends lit; a pause at the end of a signal sends nothing.
    let pattern = &pattern[..pattern.len() - usize::from(pattern.len().is_multiple_of(2))];
    if fits(pattern) {
        return Some(vec![(pattern, 0)]);
    }
    let mut writes = Vec::new();
    let mut start = 0;
    for index in (1..pattern.len()).step_by(2) {
        if pattern[index] >= FRAME_PAUSE_US {
            writes.push((&pattern[start..index], pattern[index]));
            start = index + 1;
        }
    }
    writes.push((&pattern[start..], 0));
    writes
        .iter()
        .all(|(times, _)| fits(times))
        .then_some(writes)
}

fn transmit(carrier: u32, pattern: &[u32]) -> io::Result<()> {
    let writes = writes(pattern).ok_or_else(|| io::Error::other("signal too long"))?;
    let mut device = transmitter()?;
    let mut carrier = carrier;
    control(&device, LIRC_SET_SEND_CARRIER, &mut carrier)?;
    let mut next = Instant::now();
    for (times, pause) in writes {
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        next = Instant::now();
        let bytes: Vec<u8> = times.iter().flat_map(|time| time.to_ne_bytes()).collect();
        // The write returns when the signal is over.
        if device.write(&bytes)? != bytes.len() {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        let taken: u64 = times.iter().map(|time| u64::from(*time)).sum();
        next += Duration::from_micros(taken + u64::from(pause));
    }
    Ok(())
}

/// Serves Android's consumer IR service until it disconnects.
pub fn serve(socket: &SeqPacket) -> io::Result<()> {
    let mut bytes = vec![0; MAX_RECORD];
    loop {
        let record = match socket.receive_record_into(&mut bytes) {
            Ok(record) => record,
            Err(IpcError::PeerClosed) => return Ok(()),
            Err(IpcError::Io(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io::Error::other(error)),
        };
        let Message::InfraredSend { carrier, pattern } =
            Message::decode(record.bytes).map_err(io::Error::other)?
        else {
            return Err(io::Error::other("record for the other endpoint"));
        };
        let sent = transmit(carrier, &pattern);
        if let Err(error) = &sent {
            eprintln!("droidloom-devices: infrared signal not sent: {error}");
        }
        crate::send(socket, &Message::InfraredSent { sent: sent.is_ok() })?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_signal_is_one_write_and_ends_lit() {
        assert_eq!(
            writes(&[9000, 4500, 560]),
            Some(vec![(&[9000, 4500, 560][..], 0)])
        );
        assert_eq!(
            writes(&[9000, 4500, 560, 40_000]),
            Some(vec![(&[9000, 4500, 560][..], 0)])
        );
        // A pause between two frames stays the hardware's while both fit.
        assert_eq!(writes(&[560, 40_000, 560]).unwrap().len(), 1);
    }

    #[test]
    fn a_long_signal_is_cut_at_its_pauses() {
        let mut pattern = Vec::new();
        for _ in 0..12 {
            pattern.extend_from_slice(&[9000, 4500, 560, 1690, 560, 90_000]);
        }
        let writes = writes(&pattern).unwrap();
        assert_eq!(writes.len(), 12);
        assert_eq!(writes[0], (&[9000, 4500, 560, 1690, 560][..], 90_000));
        assert_eq!(writes[11].1, 0);
    }

    #[test]
    fn a_frame_the_kernel_refuses_is_refused() {
        assert_eq!(writes(&vec![500; 1025]), None);
        assert_eq!(writes(&[600_000, 500, 600_000]), None);
    }
}
