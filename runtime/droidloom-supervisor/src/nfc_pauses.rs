//! How long Android's NFC service rests after a card that no app takes. It
//! stops the search for two seconds, after ten such cards for ten, and starts
//! counting anew when the screen turns on. Someone who tries several cards, or
//! one again and again, waits for that long until the next is found, and gets
//! no sign for it (`nfc_vibration`).
//!
//! The service reads the pauses from `DeviceConfig` once, when it starts, and
//! `DeviceConfig` keeps them. So they are set as soon as Android answers, which
//! may be too late for the service that starts then, but not for the next.

use std::os::fd::OwnedFd;
use std::path::Path;

use async_io::Async;
use futures_lite::future;

use super::host_lock::{self, RETRY, Watch};
use super::{ControlError, android_command, android_init_pid};
use crate::CellSpec;
use crate::development::{NFC_CONTROLLER, NFC_SWITCH};

/// The service's keys. A card left at the phone while its screen is on is read
/// again after each pause, so the short one lasts for the first cards only.
const PAUSES: [(&str, &str); 3] = [
    ("unknown_tag_polling_delay", "400"),
    ("unknown_tag_polling_delay_count_max", "20"),
    ("unknown_tag_polling_delay_long", "2000"),
];
/// Android that has not taken them after this many tries never will.
const TRIES: u32 = 120;

/// Sets them once for the cell that starts, if it has NFC.
pub(super) fn start(spec: &CellSpec) -> Option<Watch> {
    if !Path::new(NFC_SWITCH).exists() || !Path::new(NFC_CONTROLLER).exists() {
        return None;
    }
    let spec = spec.clone();
    host_lock::spawn("nfc-pauses", move |stop| async move {
        run(&spec, &stop).await;
    })
}

async fn run(spec: &CellSpec, stop: &Async<OwnedFd>) {
    let mut last_error = String::from("Android did not start");
    for _ in 0..TRIES {
        let stopped = future::or(
            async {
                let _ = stop.readable().await;
                true
            },
            async {
                async_io::Timer::after(RETRY).await;
                false
            },
        )
        .await;
        if stopped {
            return;
        }
        let Ok(Some(init)) = android_init_pid(spec) else {
            continue;
        };
        match set(|command| android_command::run(init, 5, command)) {
            Ok(false) => return,
            Ok(true) => {
                eprintln!("Android's pauses between NFC cards are shorter from its next start");
                return;
            }
            // Until Android's settings answer, every try fails alike.
            Err(error) => last_error = error.to_string(),
        }
    }
    eprintln!("Android's pauses between NFC cards stay as they are: {last_error}");
}

/// Sets those that differ; whether any did.
fn set(
    mut android: impl FnMut(&[&str]) -> Result<String, ControlError>,
) -> Result<bool, ControlError> {
    let mut changed = false;
    for (key, value) in PAUSES {
        let get = ["/system/bin/cmd", "device_config", "get", "nfc", key];
        if says(&android(&get)?, value) {
            continue;
        }
        let put = ["/system/bin/cmd", "device_config", "put", "nfc", key, value];
        let output = android(&put)?;
        if !says(&android(&get)?, value) {
            return Err(ControlError::Invalid(format!(
                "Android did not keep {key}: {}",
                output.trim()
            )));
        }
        changed = true;
    }
    Ok(changed)
}

/// Whether Android printed `value`. Anything around it comes from the linker.
fn says(output: &str, value: &str) -> bool {
    output.lines().any(|line| line.trim() == value)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Android's `cmd device_config`; `keeps` is whether it takes a value.
    fn android<'a>(
        values: &'a mut HashMap<String, String>,
        puts: &'a mut u32,
        keeps: bool,
    ) -> impl FnMut(&[&str]) -> Result<String, ControlError> + 'a {
        move |command| match command {
            ["/system/bin/cmd", "device_config", "get", "nfc", key] => Ok(format!(
                "WARNING: linker: x\n{}\n",
                values.get(*key).map_or("null", String::as_str)
            )),
            ["/system/bin/cmd", "device_config", "put", "nfc", key, value] => {
                *puts += 1;
                if keeps {
                    values.insert((*key).into(), (*value).into());
                }
                Ok(String::new())
            }
            _ => panic!("{command:?}"),
        }
    }

    #[test]
    fn the_pauses_are_set_once_and_again_when_lost() {
        let (mut values, mut puts) = (HashMap::new(), 0);
        assert!(set(android(&mut values, &mut puts, true)).unwrap());
        assert!(!set(android(&mut values, &mut puts, true)).unwrap());
        assert_eq!(puts, 3);
        values.insert("unknown_tag_polling_delay_long".into(), "10000".into());
        assert!(set(android(&mut values, &mut puts, true)).unwrap());
        assert_eq!(puts, 4);
        assert_eq!(values["unknown_tag_polling_delay"], "400");
        assert_eq!(values["unknown_tag_polling_delay_count_max"], "20");
        assert_eq!(values["unknown_tag_polling_delay_long"], "2000");
    }

    #[test]
    fn android_that_refuses_or_does_not_answer_is_an_error() {
        let (mut values, mut puts) = (HashMap::new(), 0);
        assert!(set(android(&mut values, &mut puts, false)).is_err());
        assert_eq!(puts, 1);
        assert!(set(|_| Err(ControlError::Invalid("no service".into()))).is_err());
    }
}
