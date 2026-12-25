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

/// Android's setting `key`; `unset` when it was never set.
pub(super) fn setting(pid: u32, table: &str, key: &str, unset: i32) -> Result<i32, ControlError> {
    let output = run(pid, 10, &["/system/bin/cmd", "settings", "get", table, key])?;
    number(&output, unset).ok_or_else(|| {
        ControlError::Invalid(format!(
            "Android did not answer its setting {key}: {}",
            output.trim()
        ))
    })
}

/// What `settings get` printed. Anything around it comes from the linker.
fn number(output: &str, unset: i32) -> Option<i32> {
    output.lines().find_map(|line| match line.trim() {
        "null" => Some(unset),
        line => line.parse().ok(),
    })
}

#[cfg(test)]
mod tests {
    use super::number;

    #[test]
    fn a_setting_is_a_number_or_was_never_set() {
        assert_eq!(number("3\n", 0), Some(3));
        assert_eq!(number("WARNING: linker: x\n0\n", 1), Some(0));
        assert_eq!(number("null\n", 1), Some(1));
        assert_eq!(number("cmd: Can't find service: settings\n", 1), None);
    }
}
