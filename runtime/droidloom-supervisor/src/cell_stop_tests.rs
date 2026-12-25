//! What a stop keeps when something of the cell cannot be removed.
use super::*;

const LIST: &[u8] = b"<?xml version='1.0'?><packages></packages>";

struct Host {
    directory: tempfile::TempDir,
    spec: CellSpec,
}

impl Host {
    /// A host with a list of apps, written by an Android that is not in
    /// the way of its cell: this process has no right to set one up.
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        fs::create_dir_all(path("data/data/system")).unwrap();
        fs::write(path("data/data/system/packages.xml"), LIST).unwrap();
        fs::create_dir_all(path("run/u1234567/root")).unwrap();
        let ids = serde_json::json!({"start": 200_000, "count": 100_000});
        let spec = serde_json::from_value(serde_json::json!({
            "host_uid": 1_234_567,
            "subordinate_uids": ids,
            "subordinate_gids": ids,
            "image_dir": path("images"),
            "vendor_image": path("images/vendor.raw.img"),
            "data_dir": path("data"),
            "runtime_dir": path("run/u1234567"),
            "render_node": "/dev/dri/renderD128",
            "denial_socket": path("native-bridge.sock"),
        }))
        .unwrap();
        Self { directory, spec }
    }

    /// A file droidloomd does not know, so that the cell's removal fails.
    fn leave_a_file(&self) {
        fs::write(self.runtime_dir().join("forgotten.xml"), "").unwrap();
    }

    fn runtime_dir(&self) -> PathBuf {
        self.directory.path().join("run/u1234567")
    }

    fn kept_list(&self) -> Option<Vec<u8>> {
        fs::read(self.directory.path().join("data/app-list/packages.xml")).ok()
    }

    /// A cell that was ready, with `program` for Android.
    fn cell(&self, program: &str, arguments: &[&str]) -> ActiveCell {
        let child = std::process::Command::new(program)
            .args(arguments)
            .spawn()
            .unwrap();
        ActiveCell {
            spec_path: self.directory.path().join("cell.json"),
            spec: self.spec.clone(),
            ready_init: std::cell::Cell::new(Some(child.id())),
            cell: DevelopmentCell::of_process(self.spec.clone(), child),
            started: Instant::now(),
            _media: None,
            _host_lock: None,
            _fprintd_relay: None,
            _keymint_relay: None,
            _power_relay: None,
            _credential_prompts: None,
            _diagnostics: None,
            _time_zone: None,
            _nfc_pauses: None,
        }
    }

    /// A daemon with that cell, whose storage job writes "archive".
    fn daemon(&self, active: ActiveCell) -> Daemon {
        let supervisor = self.directory.path().join("supervisor");
        fs::write(&supervisor, "#!/bin/sh\nprintf archive\n").unwrap();
        fs::set_permissions(&supervisor, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&active.spec_path, serde_json::to_vec(&self.spec).unwrap()).unwrap();
        let mut daemon = Daemon::new(DaemonConfig {
            socket: self.directory.path().join("control.sock"),
            supervisor,
            spec_directory: self.directory.path().into(),
        });
        daemon.active = Some(active);
        daemon
    }
}

fn poll_until_ended(daemon: &mut Daemon) -> Result<(), ControlError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while daemon.active.is_some() {
        assert!(Instant::now() < deadline, "the cell did not end");
        daemon.poll()?;
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn a_stop_that_cannot_clean_up_has_kept_the_list_of_apps() {
    let host = Host::new();
    host.leave_a_file();
    let error = host.cell("sleep", &["60"]).stop().unwrap_err().to_string();
    assert!(error.contains("not empty"), "{error}");
    assert_eq!(host.kept_list().as_deref(), Some(LIST));
}

#[test]
fn a_stop_says_when_the_storage_and_the_cleanup_both_failed() {
    let host = Host::new();
    host.leave_a_file();
    fs::remove_dir_all(&host.spec.data_dir).unwrap();
    let error = host.cell("sleep", &["60"]).stop().unwrap_err().to_string();
    assert!(error.contains("storage to the disk"), "{error}");
    assert!(error.contains("not empty"), "{error}");
}

#[test]
fn an_android_that_ends_by_itself_leaves_its_list_too() {
    for leftover in [false, true] {
        let host = Host::new();
        if leftover {
            host.leave_a_file();
        }
        let mut daemon = host.daemon(host.cell("true", &[]));
        // An error ends the daemon, and systemd empties its directory.
        assert_eq!(poll_until_ended(&mut daemon).is_err(), leftover);
        assert_eq!(host.kept_list().as_deref(), Some(LIST));
        assert_eq!(host.runtime_dir().exists(), leftover);
        let status = daemon.status(0).unwrap().message;
        assert_eq!(status.contains("teardown failed"), leftover, "{status}");
    }
}

#[test]
fn a_backup_goes_on_once_android_has_ended() {
    let host = Host::new();
    host.leave_a_file();
    let mut daemon = host.daemon(host.cell("sleep", &["60"]));
    let archive = host.directory.path().join("archive");
    let error = daemon
        .storage(
            0,
            &host.directory.path().join("cell.json"),
            Some(fs::File::create(&archive).unwrap()),
            false,
        )
        .unwrap_err()
        .to_string();
    // No cell starts here; the start says so itself.
    assert!(
        error.starts_with("backup written, but Android did not start again:"),
        "{error}"
    );
    assert_eq!(fs::read(&archive).unwrap(), b"archive");
    assert!(daemon.active.is_none());
}

#[test]
fn a_lost_list_is_reported_before_a_failed_cleanup() {
    let host = Host::new();
    host.leave_a_file();
    fs::write(
        host.spec
            .data_dir
            .join("data/system/droidloom-app-list-lost"),
        "",
    )
    .unwrap();
    let mut daemon = host.daemon(host.cell("sleep", &["60"]));
    let reason = ControlError::Invalid("the list of apps is damaged".into());
    let error = daemon.stop_without_app_list(reason).unwrap_err();
    assert_eq!(error.to_string(), "the list of apps is damaged");
    assert!(daemon.active.is_none());
}
