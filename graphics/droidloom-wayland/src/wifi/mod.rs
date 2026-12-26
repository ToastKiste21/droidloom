//! Networks Android was told to join by an NFC tag, joined by the phone.
//!
//! Android's own Wi-Fi is Droidloom's stand-in and reaches no other network.
//! When the user taps Connect for a tag, `SystemUI` sends that network here,
//! one per connection, over a channel only it is given: no app can move the
//! phone to another network this way. Names and passwords are never logged.
use futures_lite::future::block_on;
use serde::Deserialize;
use std::{
    collections::HashMap,
    env, fs, io,
    io::Read,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    time::Duration,
};
use zbus::{Connection, zvariant::Value};

mod join;
use join::{Key, Refused};

const MAX_REQUEST: u64 = 1024;
/// How long what became of it stays on the screen.
const RESULT_MS: i32 = 6000;
/// Longer than joining may take.
const JOINING_MS: i32 = 60_000;

/// A network as the tag names it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Network {
    name: String,
    /// None for an open one.
    password: Option<String>,
}

impl Network {
    fn parse(request: &[u8]) -> Option<Self> {
        let network: Self = serde_json::from_slice(request).ok()?;
        let named = (1..=32).contains(&network.name.len()) && !network.name.contains('\0');
        // A passphrase, or the key itself in hex.
        let keyed = network.password.as_ref().is_none_or(|key| match key.len() {
            8..=63 => key.bytes().all(|byte| (0x20..0x7f).contains(&byte)),
            64 => key.bytes().all(|byte| byte.is_ascii_hexdigit()),
            _ => false,
        });
        (named && keyed).then_some(network)
    }
}

/// Listens at `path` for the life of the process.
pub fn start(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => return Err(io::Error::other("Wi-Fi endpoint is not a socket")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    // Private host parent and system-only guest mount protect this path.
    fs::set_permissions(path, fs::Permissions::from_mode(0o666))?;
    std::thread::Builder::new()
        .name("droidloom-wifi".into())
        .spawn(move || {
            droidloom_cpu_placement::current(droidloom_cpu_placement::Role::Background);
            // One after the other: the phone has one Wi-Fi.
            for stream in listener.incoming() {
                match stream.and_then(|stream| read(&stream)) {
                    Ok(network) => connect(&network),
                    Err(error) => eprintln!("Droidloom Wi-Fi request rejected: {error}"),
                }
            }
        })?;
    Ok(())
}

fn read(stream: &UnixStream) -> io::Result<Network> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut request = Vec::new();
    stream.take(MAX_REQUEST + 1).read_to_end(&mut request)?;
    if request.len() as u64 > MAX_REQUEST {
        return Err(io::Error::other("too long"));
    }
    Network::parse(&request).ok_or_else(|| io::Error::other("not a network"))
}

fn connect(network: &Network) {
    let words = Words::current();
    let mut notice = Notice::new();
    notice.show(words.joining, &network.name, JOINING_MS);
    let said = if network.password.is_some() {
        Key::Psk
    } else {
        Key::Open
    };
    match join::join(&network.name, network.password.as_deref(), said) {
        Ok(()) => {
            eprintln!("Droidloom Wi-Fi: joined the network of a tag");
            notice.show(words.joined, &network.name, RESULT_MS);
        }
        Err(why) => {
            eprintln!("Droidloom Wi-Fi: a tag's network was not joined: {}", why.0);
            let body = format!("{}: {}", network.name, words.reason(why));
            notice.show(words.not_joined, &body, RESULT_MS);
        }
    }
}

/// One notification on the desktop that changes its words.
struct Notice {
    bus: Option<Connection>,
    id: u32,
}

impl Notice {
    fn new() -> Self {
        Self {
            bus: block_on(Connection::session()).ok(),
            id: 0,
        }
    }

    fn show(&mut self, summary: &str, body: &str, timeout_ms: i32) {
        let Some(bus) = &self.bus else { return };
        // Bodies are markup.
        let body = body
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let hints = HashMap::from([("transient", Value::from(true))]);
        let shown = block_on(bus.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "Android",
                self.id,
                "network-wireless",
                summary,
                body,
                Vec::<&str>::new(),
                hints,
                timeout_ms,
            ),
        ));
        match shown.and_then(|reply| reply.body().deserialize()) {
            Ok(id) => self.id = id,
            Err(_) => eprintln!("Droidloom Wi-Fi: the desktop shows no notice"),
        }
    }
}

struct Words {
    german: bool,
    joining: &'static str,
    joined: &'static str,
    not_joined: &'static str,
}

impl Words {
    /// In the session's language, as gettext finds it for messages.
    fn current() -> Self {
        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .filter_map(env::var_os)
            .find(|value| !value.is_empty())
            .unwrap_or_default();
        Self::of(&locale.to_string_lossy())
    }

    fn of(locale: &str) -> Self {
        let language = locale.split(['_', '.', '@']).next().unwrap_or_default();
        if language.eq_ignore_ascii_case("de") {
            Self {
                german: true,
                joining: "WLAN wird verbunden …",
                joined: "Mit WLAN verbunden",
                not_joined: "WLAN nicht verbunden",
            }
        } else {
            Self {
                german: false,
                joining: "Connecting to Wi-Fi…",
                joined: "Connected to Wi-Fi",
                not_joined: "Wi-Fi not connected",
            }
        }
    }

    fn reason(&self, why: Refused) -> &'static str {
        if !self.german {
            return why.0;
        }
        match why {
            join::NO_MANAGER => "WLAN antwortet nicht",
            join::OFF => "WLAN ist aus",
            join::OUT_OF_RANGE => "das Netz ist nicht in Reichweite",
            join::OTHERWISE => "das Netz ist anders geschützt, als der Tag sagt",
            join::WRONG_PASSWORD => "das Passwort ist falsch",
            join::NOT_ALLOWED => "WLAN darf nicht geändert werden",
            join::SILENT => "das Netz antwortet nicht",
            join::NOT_LET_IN => "das Netz hat das Handy nicht hineingelassen",
            join::ELSEWHERE => "inzwischen wurde ein anderes Netz verbunden",
            _ => "das Netz wurde nicht verbunden",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn only_networks_a_tag_can_name_are_taken() {
        let key = "a".repeat(64);
        for good in [
            r#"{"name":"Guests"}"#.to_owned(),
            r#"{"name":"Gäste 1","password":"long word"}"#.to_owned(),
            format!(r#"{{"name":"Guests","password":"{key}"}}"#),
        ] {
            assert!(Network::parse(good.as_bytes()).is_some(), "{good}");
        }
        for bad in [
            String::new(),
            "Guests".to_owned(),
            r#"{"name":""}"#.to_owned(),
            r#"{"name":"a\u0000b"}"#.to_owned(),
            format!(r#"{{"name":"{}"}}"#, "a".repeat(33)),
            r#"{"name":"Guests","password":"short"}"#.to_owned(),
            r#"{"name":"Guests","password":"long\nword"}"#.to_owned(),
            format!(r#"{{"name":"Guests","password":"{}g"}}"#, "a".repeat(63)),
            r#"{"name":"Guests","device":"wlan1"}"#.to_owned(),
        ] {
            assert!(Network::parse(bad.as_bytes()).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_request_ends_with_its_connection_and_has_a_limit() {
        let send = |request: &[u8]| {
            let (mut to, from) = UnixStream::pair().unwrap();
            to.write_all(request).unwrap();
            drop(to);
            read(&from)
        };
        let network = send(br#"{"name":"Guests","password":"long word"}"#).unwrap();
        assert_eq!(network.name, "Guests");
        assert_eq!(network.password.as_deref(), Some("long word"));
        let mut long = br#"{"name":"Guests"}"#.to_vec();
        long.resize(2000, b' ');
        assert!(send(&long).is_err());
    }

    #[test]
    fn every_reason_has_german_words() {
        let words = Words::of("de_DE.UTF-8");
        for why in [
            join::NO_MANAGER,
            join::OFF,
            join::OUT_OF_RANGE,
            join::OTHERWISE,
            join::WRONG_PASSWORD,
            join::NOT_ALLOWED,
            join::SILENT,
            join::NOT_LET_IN,
            join::ELSEWHERE,
            join::NOT_TAKEN,
        ] {
            assert_ne!(words.reason(why), why.0);
            assert_eq!(Words::of("den_CA").reason(why), why.0);
        }
    }
}
