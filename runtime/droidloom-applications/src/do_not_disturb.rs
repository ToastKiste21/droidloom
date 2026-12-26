//! Android follows Denial's "Do not disturb".
//!
//! `deniald` sends its settings document at the start and after each change;
//! `notifications.doNotDisturb` is the switch. It goes to Android at the start,
//! when it changes and when Android started again, perhaps with other storage.
//! Nothing comes back: `droidloomd` leaves alone
//! what the person turned on in Android itself while the switch is off. Without
//! Denial, as on another desktop, this stays silent and looks for it once a
//! minute.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use async_io::{Async, Timer};
use droidloom_supervisor::control::{ControlRequest, request};
use futures_lite::io::BufReader;
use futures_lite::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, future};
use serde_json::Value;

const SUBSCRIBE: &[u8] = b"{\"version\":1,\"id\":1,\"method\":\"settings.document.subscribe\"}\n";
/// Denial takes documents up to 256 KiB; as text in JSON they can double.
const MAX_LINE: usize = 1024 * 1024;
/// The first wait for a missing Denial or Android. Each further one is twice as
/// long, up to `LONGEST_WAIT`.
const RETRY: Duration = Duration::from_secs(2);
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// Tells the thread of [`follow`] that Android started.
pub struct Starts(Option<UnixStream>);

impl Starts {
    pub fn android_started(&mut self) {
        // Without the thread nobody has to know.
        if let Some(starts) = &mut self.0 {
            let _ = starts.write_all(&[1]);
        }
    }
}

/// Follows the switch on its own thread for the life of the process.
pub fn follow(socket: PathBuf) -> Starts {
    let Some(denial) = denial_socket(
        std::env::var_os("DENIAL_SOCKET"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    ) else {
        return Starts(None);
    };
    let spawned = UnixStream::pair().and_then(|(starts, started)| {
        // The catalog never waits for this thread.
        starts.set_nonblocking(true)?;
        let started = Async::new(started)?;
        thread::Builder::new()
            .name("droidloom-quiet".into())
            .spawn(move || future::block_on(run(&denial, socket, &started)))?;
        Ok(starts)
    });
    if let Err(error) = &spawned {
        eprintln!("droidloom-applications: do not disturb unavailable: {error}");
    }
    Starts(spawned.ok())
}

fn denial_socket(socket: Option<OsString>, runtime: Option<OsString>) -> Option<PathBuf> {
    let set = |value: Option<OsString>| value.filter(|value| !value.is_empty()).map(PathBuf::from);
    set(socket).or_else(|| Some(set(runtime)?.join("denial/control.sock")))
}

async fn run(denial: &Path, socket: PathBuf, started: &Async<UnixStream>) {
    let mut android = Android {
        socket,
        wanted: None,
        told: None,
        reported: false,
    };
    let mut wait = RETRY;
    let mut reported = false;
    loop {
        let since = Instant::now();
        let result = watch(denial, &mut android, started).await;
        // Denial was there for a while: it is likely to come back soon.
        if since.elapsed() >= LONGEST_WAIT {
            wait = RETRY;
        }
        // A missing Denial is no error, one that answers otherwise is.
        if let Err(error) = result
            && error.kind() == io::ErrorKind::InvalidData
            && !reported
        {
            eprintln!("droidloom-applications: do not disturb not followed: {error}");
            reported = true;
        }
        Timer::after(wait).await;
        wait = (wait * 2).min(LONGEST_WAIT);
    }
}

enum Event {
    /// Denial's settings are in.
    Settings,
    AndroidStarted,
    Retry,
}

/// Waits for the next start of Android.
async fn next_start(mut started: &Async<UnixStream>) -> io::Result<Event> {
    match started.read(&mut [0; 64]).await {
        Ok(count) if count > 0 => Ok(Event::AndroidStarted),
        // Nobody says so any more.
        _ => future::pending().await,
    }
}

/// Follows Denial's switch until its socket closes.
async fn watch(
    denial: &Path,
    android: &mut Android,
    started: &Async<UnixStream>,
) -> io::Result<()> {
    let mut stream = Async::<UnixStream>::connect(denial).await?;
    stream.write_all(SUBSCRIBE).await?;
    let mut answers = BufReader::new(stream);
    let mut line = Vec::new();
    let mut wait = RETRY;
    loop {
        let behind = android.is_behind();
        let next = async {
            next_line(&mut answers, &mut line)
                .await
                .map(|()| Event::Settings)
        };
        let retry = async {
            if !behind {
                return future::pending().await;
            }
            Timer::after(wait).await;
            Ok(Event::Retry)
        };
        match future::or(next, future::or(next_start(started), retry)).await? {
            Event::Settings => {
                let quiet = do_not_disturb(&line)?;
                line.clear();
                if android.wanted != Some(quiet) {
                    android.wanted = Some(quiet);
                    wait = RETRY;
                }
            }
            Event::AndroidStarted => {
                android.told = None;
                wait = RETRY;
            }
            Event::Retry => wait = (wait * 2).min(LONGEST_WAIT),
        }
        android.follow();
    }
}

/// Appends up to the end of the line. What arrived stays in `line` when the
/// caller stops waiting, so the next call goes on from there.
async fn next_line(
    answers: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> io::Result<()> {
    loop {
        let bytes = answers.fill_buf().await?;
        if bytes.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let end = bytes.iter().position(|byte| *byte == b'\n');
        let taken = end.map_or(bytes.len(), |end| end + 1);
        line.extend_from_slice(&bytes[..taken]);
        answers.consume(taken);
        if line.len() > MAX_LINE {
            return Err(invalid("Denial's settings are too long"));
        }
        if end.is_some() {
            return Ok(());
        }
    }
}

/// The switch in one published settings document. Denial leaves out what was
/// never changed.
fn do_not_disturb(line: &[u8]) -> io::Result<bool> {
    let answer: Value = serde_json::from_slice(line)?;
    let document = answer["result"]["document"]
        .as_str()
        .filter(|_| answer["ok"] == true)
        .ok_or_else(|| invalid("Denial does not publish its settings"))?;
    let document: Value = serde_json::from_str(document)?;
    Ok(document["notifications"]["doNotDisturb"] == true)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Android's side: what it should do and what it was told.
struct Android {
    socket: PathBuf,
    wanted: Option<bool>,
    told: Option<bool>,
    reported: bool,
}

impl Android {
    fn is_behind(&self) -> bool {
        self.wanted.is_some() && self.wanted != self.told
    }

    fn follow(&mut self) {
        let Some(quiet) = self.wanted.filter(|_| self.is_behind()) else {
            return;
        };
        let switch = ControlRequest::SetDoNotDisturb { enabled: quiet };
        let deferred = match request(&self.socket, &switch) {
            Ok(response) if response.ok => {
                self.told = Some(quiet);
                self.reported = false;
                return;
            }
            Ok(response) => response.message,
            Err(error) => error.to_string(),
        };
        // Android is stopped or still booting: once in the log, then quietly.
        if !self.reported {
            eprintln!("droidloom-applications: do not disturb deferred: {deferred}");
            self.reported = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::mpsc::{Receiver, channel};
    use std::thread;
    use std::time::Duration;

    use super::{Async, Starts, denial_socket, do_not_disturb, future, run};

    const QUIET: &str = r#"{"command":"set_do_not_disturb","enabled":true}"#;
    const LOUD: &str = r#"{"command":"set_do_not_disturb","enabled":false}"#;

    fn published(document: &str) -> String {
        let result = serde_json::json!({"revision": 1, "document": document});
        serde_json::json!({"version": 1, "id": 1, "ok": true, "result": result}).to_string() + "\n"
    }

    fn switch(on: bool) -> String {
        published(&format!(
            r#"{{"schema":30,"notifications":{{"doNotDisturb":{on}}}}}"#
        ))
    }

    /// Denial and droidloomd as this module sees them.
    struct Host {
        directory: tempfile::TempDir,
        denial: UnixListener,
        requests: Receiver<String>,
    }

    impl Host {
        /// droidloomd gives `answers` one after the other, then succeeds.
        fn new(mut answers: Vec<&'static str>) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let denial = UnixListener::bind(directory.path().join("denial.sock")).unwrap();
            let droidloomd = UnixListener::bind(directory.path().join("control.sock")).unwrap();
            let (sender, requests) = channel();
            answers.reverse();
            thread::spawn(move || {
                for stream in droidloomd.incoming() {
                    let mut stream = stream.unwrap();
                    let mut text = String::new();
                    stream.read_to_string(&mut text).unwrap();
                    let answer = answers
                        .pop()
                        .unwrap_or(r#"{"ok":true,"state":"running","message":""}"#);
                    stream.write_all(answer.as_bytes()).unwrap();
                    drop(stream);
                    if sender.send(text).is_err() {
                        break;
                    }
                }
            });
            Self {
                directory,
                denial,
                requests,
            }
        }

        fn follow(&self) -> Starts {
            let path = |name: &str| self.directory.path().join(name);
            let (denial, socket) = (path("denial.sock"), path("control.sock"));
            let (starts, started) = UnixStream::pair().unwrap();
            let started = Async::new(started).unwrap();
            thread::spawn(move || future::block_on(run(&denial, socket, &started)));
            Starts(Some(starts))
        }

        fn subscriber(&self) -> UnixStream {
            let (stream, _) = self.denial.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            assert!(line.contains("settings.document.subscribe"), "{line}");
            stream
        }

        fn asked(&self) -> String {
            self.requests.recv_timeout(Duration::from_secs(20)).unwrap()
        }

        fn asked_nothing(&self) {
            let more = self.requests.recv_timeout(Duration::from_millis(300));
            assert!(more.is_err(), "{more:?}");
        }
    }

    #[test]
    fn android_hears_of_changed_switches_only() {
        let host = Host::new(Vec::new());
        host.follow();
        let mut denial = host.subscriber();
        denial.write_all(switch(true).as_bytes()).unwrap();
        assert_eq!(host.asked(), QUIET);
        // Another setting changed, and one document arrives in two parts.
        denial.write_all(switch(true).as_bytes()).unwrap();
        host.asked_nothing();
        let text = switch(false);
        let (first, second) = text.split_at(40);
        denial.write_all(first.as_bytes()).unwrap();
        host.asked_nothing();
        denial.write_all(second.as_bytes()).unwrap();
        assert_eq!(host.asked(), LOUD);
        // Denial restarts with the same settings.
        drop(denial);
        let mut denial = host.subscriber();
        denial.write_all(switch(false).as_bytes()).unwrap();
        host.asked_nothing();
        denial.write_all(switch(true).as_bytes()).unwrap();
        assert_eq!(host.asked(), QUIET);
    }

    #[test]
    fn an_android_that_starts_again_is_told_again() {
        let host = Host::new(Vec::new());
        let mut starts = host.follow();
        let mut denial = host.subscriber();
        denial.write_all(switch(true).as_bytes()).unwrap();
        assert_eq!(host.asked(), QUIET);
        starts.android_started();
        assert_eq!(host.asked(), QUIET);
        host.asked_nothing();
        // Without anyone to say so it goes on.
        drop(starts);
        host.asked_nothing();
        denial.write_all(switch(false).as_bytes()).unwrap();
        assert_eq!(host.asked(), LOUD);
    }

    #[test]
    fn a_start_says_off_once() {
        let host = Host::new(Vec::new());
        host.follow();
        let mut denial = host.subscriber();
        denial.write_all(published("{}").as_bytes()).unwrap();
        assert_eq!(host.asked(), LOUD);
        host.asked_nothing();
    }

    #[test]
    fn a_starting_android_is_told_later() {
        let host = Host::new(vec![
            r#"{"ok":false,"state":"running","message":"Android is still starting"}"#,
        ]);
        host.follow();
        let mut denial = host.subscriber();
        denial.write_all(switch(true).as_bytes()).unwrap();
        assert_eq!(host.asked(), QUIET);
        assert_eq!(host.asked(), QUIET);
        host.asked_nothing();
    }

    #[test]
    fn the_switch_is_off_unless_the_document_says_on() {
        assert!(do_not_disturb(switch(true).as_bytes()).unwrap());
        for document in [
            "{}",
            r#"{"notifications":{}}"#,
            r#"{"notifications":{"doNotDisturb":1}}"#,
        ] {
            assert!(!do_not_disturb(published(document).as_bytes()).unwrap());
        }
        let refused = br#"{"version":1,"id":1,"ok":false,"error":{"code":"unknown_method"}}"#;
        assert!(do_not_disturb(refused).is_err());
        assert!(do_not_disturb(b"not json\n").is_err());
    }

    #[test]
    fn denial_is_found_as_its_protocol_says() {
        let socket = |socket: Option<&str>, runtime: Option<&str>| {
            denial_socket(socket.map(Into::into), runtime.map(Into::into))
                .map(|path| path.to_str().unwrap().to_owned())
        };
        assert_eq!(
            socket(Some("/a/b.sock"), Some("/run/user/1")).as_deref(),
            Some("/a/b.sock")
        );
        assert_eq!(
            socket(Some(""), Some("/run/user/1")).as_deref(),
            Some("/run/user/1/denial/control.sock")
        );
        assert_eq!(socket(None, None), None);
    }
}
