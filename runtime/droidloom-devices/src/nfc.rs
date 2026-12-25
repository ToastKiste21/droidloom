//! A short vibration when a card comes to the phone. Android's NFC service
//! gives a sign only when an app takes the card. Its HAL says here that a card
//! came, once for as long as it stays and nothing about it, and the broker
//! vibrates as it does for Android, unless the user turned that off
//! (`droidloom_contracts::nfc_vibration`).

use std::time::{Duration, Instant};

use droidloom_contracts::nfc_vibration::{self, NfcVibration};
use droidloom_device_protocol::Step;

/// The sign for a card.
pub const SIGN: [Step; 1] = [Step {
    ms: 90,
    intensity: 1.0,
}];
/// How long Android's NFC service vibrates when an app takes a card
/// (`NfcInjector`).
const ANDROIDS_SIGN: Duration = Duration::from_millis(200);
/// It does so once it read the card, at the latest this long after it came.
const READING: Duration = Duration::from_secs(2);

/// Whether the user wants the sign. Read for each card: they come rarely.
pub fn wanted() -> bool {
    // SAFETY: credential query has no side effects.
    let path = nfc_vibration::path(unsafe { libc::geteuid() });
    std::fs::read(path)
        .map(|bytes| NfcVibration::parse(&bytes))
        .unwrap_or_default()
        .enabled
}

/// Keeps Android's own sign for a card from following the broker's.
#[derive(Default)]
pub struct Given {
    /// When the broker gave its sign, until Android's was left out.
    sign: Option<Instant>,
    /// Until when Android takes its own sign to play.
    left_out: Option<Instant>,
}

impl Given {
    /// The sign for a card played.
    pub fn sign(&mut self, now: Instant) {
        self.sign = Some(now);
    }

    /// Whether `steps`, which Android wants played now, are its sign for the
    /// card the broker just gave one for. Only the length tells: any other
    /// single vibration that long, that soon after a card, is left out with it.
    pub fn stands_for(&mut self, steps: &[Step], now: Instant) -> bool {
        let [step] = steps else { return false };
        let length = Duration::from_millis(u64::from(step.ms));
        // Where the motor takes strengths, Android sets this one's next.
        if self.left_out.is_some_and(|end| now < end) && length <= ANDROIDS_SIGN {
            return true;
        }
        let same_card = self
            .sign
            .is_some_and(|sign| now.saturating_duration_since(sign) < READING);
        if !same_card || length != ANDROIDS_SIGN {
            return false;
        }
        self.sign = None;
        self.left_out = Some(now + ANDROIDS_SIGN);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(ms: u32) -> [Step; 1] {
        [Step { ms, intensity: 0.5 }]
    }

    fn after(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn hapticd_takes_the_sign() {
        assert!(droidloom_device_protocol::valid_pattern(&SIGN));
    }

    #[test]
    fn androids_own_sign_for_the_card_is_left_out_once() {
        let (mut given, start) = (Given::default(), Instant::now());
        assert!(!given.stands_for(&one(200), start));
        given.sign(start);
        assert!(given.stands_for(&one(200), after(start, 300)));
        // The strength of the same vibration, for what is left of it.
        assert!(given.stands_for(&one(199), after(start, 301)));
        assert!(!given.stands_for(&one(200), after(start, 600)));
    }

    #[test]
    fn other_vibrations_play() {
        let (mut given, start) = (Given::default(), Instant::now());
        given.sign(start);
        assert!(!given.stands_for(&one(14), after(start, 100)));
        assert!(!given.stands_for(&one(500), after(start, 100)));
        assert!(!given.stands_for(&[one(200)[0], one(200)[0]], after(start, 100)));
        assert!(!given.stands_for(&[], after(start, 100)));
        // Long after the card, 200 ms are somebody else's.
        assert!(!given.stands_for(&one(200), after(start, 2000)));
    }

    #[test]
    fn each_card_has_its_own() {
        let (mut given, start) = (Given::default(), Instant::now());
        for card in 0..3 {
            let came = after(start, card * 1500);
            given.sign(came);
            assert!(given.stands_for(&one(200), after(came, 700)));
        }
    }
}
