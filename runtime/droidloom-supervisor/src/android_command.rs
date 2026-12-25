//! Android's own commands, run in the cell with the rights of its init.

use std::process::Stdio;

use super::{ControlError, diagnostics};

/// Runs `command` in the cell of init `pid` for at most `seconds`, and returns
/// what it printed. The daemon answers one request at a time and waits for it.
pub(super) fn run(pid: u32, seconds: u32, command: &[&str]) -> Result<String, ControlError> {
    let mut nsenter = droidloom_cpu_placement::command("timeout");
    nsenter
        .arg("--kill-after=0.5s")
        .arg(format!("{seconds}s"))
        .args(["nsenter", "--target"])
        .arg(pid.to_string())
        .args([
            "--mount", "--uts", "--ipc", "--net", "--pid", "--cgroup", "--root", "--wd", "--env",
            "--",
        ])
        .args(command);
    diagnostics::capture_with_stdin(&mut nsenter, Stdio::null())
}
