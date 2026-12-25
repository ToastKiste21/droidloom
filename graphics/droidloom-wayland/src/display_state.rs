//! Tells the device broker how the phone's panel shows its picture.
//!
//! Android's motion sensors measure along the picture's axes and rest while
//! the panel is dark. Both come from the compositor, and it gives an
//! output's power to one client only, which is the presenter. So the
//! presenter writes them to `display.state` beside its sockets: `on` or
//! `off`, and the output's transform in degrees, as in `on 90`. The file is
//! replaced as a whole on each change, which wakes a broker that follows it.

use std::fs;
use std::io;
use std::path::PathBuf;

use wayland_client::protocol::wl_output;

const FILE: &str = "display.state";

/// A name DRM gives a panel that is built in: only that one turns with the
/// sensors.
fn built_in(name: &str) -> bool {
    ["DSI-", "eDP-", "LVDS-", "DPI-"]
        .iter()
        .any(|kind| name.starts_with(kind))
}

/// The transform in degrees as Wayland counts them, counterclockwise. A
/// mirrored output has none a sensor's axes could follow.
fn degrees(transform: wl_output::Transform) -> u32 {
    match transform {
        wl_output::Transform::_90 => 90,
        wl_output::Transform::_180 => 180,
        wl_output::Transform::_270 => 270,
        _ => 0,
    }
}

/// The built-in panel's turn among the outputs, 0 without one.
pub(crate) fn panel_turn<'a>(
    outputs: impl IntoIterator<Item = (Option<&'a str>, wl_output::Transform)>,
) -> u32 {
    outputs
        .into_iter()
        .find(|(name, _)| name.is_some_and(built_in))
        .map_or(0, |(_, transform)| degrees(transform))
}

/// The file, and what it says.
pub(crate) struct DisplayState {
    path: PathBuf,
    written: Option<(bool, u32)>,
}

impl DisplayState {
    /// Beside the presenter's socket.
    pub(crate) fn beside(socket: &std::path::Path) -> Self {
        Self {
            path: socket.with_file_name(FILE),
            written: None,
        }
    }

    /// Writes a change. Without the compositor's word on its power, the
    /// panel counts as lit.
    pub(crate) fn publish(&mut self, powered: Option<bool>, turn: u32) {
        let state = (powered.unwrap_or(true), turn);
        if self.written == Some(state) {
            return;
        }
        match self.write(state) {
            Ok(()) => self.written = Some(state),
            // The sensors go on as they were.
            Err(error) => eprintln!("Droidloom display state: {error}"),
        }
    }

    fn write(&self, (lit, turn): (bool, u32)) -> io::Result<()> {
        let new = self.path.with_extension("state.new");
        let power = if lit { "on" } else { "off" };
        fs::write(&new, format!("{power} {turn}\n"))?;
        fs::rename(new, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wl_output::Transform;

    #[test]
    fn only_the_built_in_panel_turns_the_sensors() {
        let monitor = (Some("DP-1"), Transform::_180);
        let panel = (Some("DSI-2"), Transform::_270);
        assert_eq!(panel_turn([monitor, panel]), 270);
        assert_eq!(panel_turn([monitor]), 0);
        assert_eq!(panel_turn([(None, Transform::_90)]), 0);
        assert_eq!(panel_turn([(Some("eDP-1"), Transform::Flipped90)]), 0);
    }

    #[test]
    fn changes_replace_the_file() {
        let folder =
            std::env::temp_dir().join(format!("droidloom-display-state-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let mut state = DisplayState::beside(&folder.join("native-bridge.sock"));
        let file = folder.join(FILE);
        state.publish(None, 0);
        assert_eq!(fs::read_to_string(&file).unwrap(), "on 0\n");
        state.publish(Some(false), 90);
        assert_eq!(fs::read_to_string(&file).unwrap(), "off 90\n");
        // Nothing changed: the file is not written, and wakes no one.
        fs::remove_file(&file).unwrap();
        state.publish(Some(false), 90);
        assert!(!file.exists());
        fs::remove_dir_all(folder).unwrap();
    }
}
