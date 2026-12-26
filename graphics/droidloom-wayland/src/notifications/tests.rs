use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};
use zbus::zvariant::OwnedValue;
#[derive(Debug)]
enum Observed {
    Posted(
        u32,
        u32,
        String,
        Vec<String>,
        HashMap<String, OwnedValue>,
        i32,
    ),
    Closed(u32),
}
struct Server {
    next: Arc<AtomicU32>,
    events: async_channel::Sender<Observed>,
}
#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    fn get_capabilities(&self) -> Vec<&str> {
        vec!["actions", "body", "body-markup", "icon-static"]
    }
    async fn notify(
        &self,
        _app: &str,
        replaces: u32,
        _icon: &str,
        _title: &str,
        body: &str,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces != 0 {
            replaces
        } else {
            self.next.fetch_add(1, Ordering::SeqCst)
        };
        self.events
            .send(Observed::Posted(
                id,
                replaces,
                body.to_string(),
                actions,
                hints,
                expire_timeout,
            ))
            .await
            .unwrap();
        id
    }
    async fn close_notification(&self, id: u32) {
        self.events.send(Observed::Closed(id)).await.unwrap();
    }
}
struct Bus(std::process::Child);
impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn note(version: &str) -> Note {
    Note {
        key: "0|test.app|1".into(),
        version: version.into(),
        package: "test.app".into(),
        app: "Test".into(),
        title: "Hello".into(),
        body: "<b>text & more</b>".into(),
        actions: vec![
            Action {
                key: "default".into(),
                label: "Open".into(),
            },
            Action {
                key: "action-0".into(),
                label: "Action".into(),
            },
        ],
        urgency: 1,
        ongoing: false,
        clearable: true,
        icon: "7f".repeat(48 * 48 * 4),
        alert: true,
        transient: false,
        ringing: None,
        visibility: None,
        group: String::new(),
        summary: false,
        when: 1_700_000_000_000,
        progress: -1,
        category: String::new(),
        user: 0,
        component: String::new(),
        large_icon: String::new(),
        messages: vec![],
    }
}
async fn frame(socket: &Async<UnixStream>, value: serde_json::Value) {
    let bytes = serde_json::to_vec(&value).unwrap();
    let header = (bytes.len() as u32).to_be_bytes();
    // Exercise headers and bodies split at non-record boundaries.
    for b in header {
        (&*socket).write_all(&[b]).await.unwrap();
    }
    for chunk in bytes.chunks(317) {
        (&*socket).write_all(chunk).await.unwrap();
    }
}
async fn snapshot(socket: &Async<UnixStream>, notes: &[Note]) {
    frame(socket, serde_json::json!({"type":"begin"})).await;
    for n in notes {
        frame(socket, serde_json::json!({"type":"post","notification":n})).await;
    }
    frame(socket, serde_json::json!({"type":"end"})).await;
}
async fn timeout<T>(f: impl std::future::Future<Output = T>) -> T {
    future::race(f, async {
        async_io::Timer::after(Duration::from_secs(5)).await;
        panic!("notification test timed out")
    })
    .await
}
async fn reply(socket: &Async<UnixStream>) -> serde_json::Value {
    let mut header = [0; 4];
    timeout((&*socket).read_exact(&mut header)).await.unwrap();
    let mut bytes = vec![0; u32::from_be_bytes(header) as usize];
    timeout((&*socket).read_exact(&mut bytes)).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}
async fn quiet(rx: &async_channel::Receiver<Observed>) {
    future::race(
        async { panic!("unexpected desktop event: {:?}", rx.recv().await) },
        async {
            async_io::Timer::after(Duration::from_millis(100)).await;
        },
    )
    .await
}
#[test]
fn dbus_and_android_socket_lifecycle() {
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut address = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    let _bus = Bus(child);
    future::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notification.sock");
        let listener = Async::new(UnixListener::bind(&path).unwrap()).unwrap();
        let (tx, rx) = async_channel::bounded(128);
        let server = zbus::connection::Builder::address(address.trim())
            .unwrap()
            .name(NAME)
            .unwrap()
            .serve_at(
                PATH,
                Server {
                    next: Arc::new(AtomicU32::new(100)),
                    events: tx.clone(),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        let conn = zbus::connection::Builder::address(address.trim())
            .unwrap()
            .build()
            .await
            .unwrap();
        let state = dir.path().join("state");
        let grants = HostGrants::default();
        let bridge = serve(&listener, &state, conn, unsafe { libc::getuid() }, &grants);
        let checks = async {
            let socket = Async::<UnixStream>::connect(&path).await.unwrap();
            frame(&socket, serde_json::json!({"type":"hello","abi":3})).await;
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"hello","abi":3,"features":["ringing","visibility","toast"]})
            );
            snapshot(&socket, &[note("v1")]).await;
            match timeout(rx.recv()).await.unwrap() {
                Observed::Posted(100, 0, body, actions, hints, expire_timeout) => {
                    assert_eq!(expire_timeout, -1);
                    assert_eq!(body, "&lt;b&gt;text &amp; more&lt;/b&gt;");
                    assert_eq!(actions, ["default", "Open", "action-0", "Action"]);
                    assert!(hints.contains_key("image-data"));
                    assert!(bool::try_from(hints.get("suppress-sound").unwrap()).unwrap());
                    // A snapshot replays what Android already showed.
                    assert!(!bool::try_from(hints.get("x-denial-alert").unwrap()).unwrap());
                }
                other => panic!("{other:?}"),
            }
            frame(
                &socket,
                serde_json::json!({"type":"post","notification":note("v1")}),
            )
            .await;
            quiet(&rx).await;
            frame(
                &socket,
                serde_json::json!({"type":"post","notification":note("v2")}),
            )
            .await;
            match timeout(rx.recv()).await.unwrap() {
                Observed::Posted(100, 100, _, _, hints, _) => {
                    // A live post carries Android's own heads-up decision.
                    assert!(bool::try_from(hints.get("x-denial-alert").unwrap()).unwrap());
                    assert_eq!(
                        i64::try_from(hints.get("x-denial-time").unwrap()).unwrap(),
                        1_700_000_000_000
                    );
                    assert!(!hints.contains_key("desktop-entry"));
                }
                other => panic!("{other:?}"),
            }
            // The host's token for this tap goes to the app's next activation.
            for (member, body) in [
                ("ActivationToken", (100u32, "host-token")),
                ("ActionInvoked", (100u32, "action-0")),
            ] {
                server
                    .emit_signal(None::<&str>, PATH, NAME, member, &body)
                    .await
                    .unwrap();
            }
            let action = reply(&socket).await;
            assert_eq!(action["type"], "action");
            assert_eq!(action["version"], "v2");
            assert_eq!(action["action"], "action-0");
            assert_eq!(grants.take("test.app").as_deref(), Some("host-token"));
            assert_eq!(grants.take("test.app"), None);
            // A different bus peer cannot forge notification-server actions.
            let stranger = zbus::connection::Builder::address(address.trim())
                .unwrap()
                .build()
                .await
                .unwrap();
            stranger
                .emit_signal(
                    None::<&str>,
                    PATH,
                    NAME,
                    "ActionInvoked",
                    &(100u32, "default"),
                )
                .await
                .unwrap();
            server
                .emit_signal(
                    None::<&str>,
                    PATH,
                    NAME,
                    "NotificationClosed",
                    &(100u32, 1u32),
                )
                .await
                .unwrap();
            snapshot(&socket, &[note("v2")]).await;
            quiet(&rx).await;
            snapshot(&socket, &[note("v3")]).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Posted(101, 0, ..)
            ));
            server
                .emit_signal(
                    None::<&str>,
                    PATH,
                    NAME,
                    "NotificationClosed",
                    &(101u32, 2u32),
                )
                .await
                .unwrap();
            let dismissal = reply(&socket).await;
            assert_eq!(dismissal["type"], "dismiss");
            assert_eq!(dismissal["version"], "v3");
            snapshot(&socket, &[]).await;
            quiet(&rx).await;
            snapshot(&socket, &[note("v4")]).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Posted(102, 0, ..)
            ));
            // Reconnecting Android sends a snapshot without duplicating an unchanged item.
            drop(socket);
            let socket = Async::<UnixStream>::connect(&path).await.unwrap();
            frame(&socket, serde_json::json!({"type":"hello","abi":3})).await;
            assert_eq!(
                reply(&socket).await,
                serde_json::json!({"type":"hello","abi":3,"features":["ringing","visibility","toast"]})
            );
            snapshot(&socket, &[note("v4")]).await;
            quiet(&rx).await;
            frame(
                &socket,
                serde_json::json!({"type":"remove","key":note("v4").key,"version":"v4"}),
            )
            .await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Closed(102)
            ));
            snapshot(&socket, &[note("v5")]).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Posted(103, 0, ..)
            ));
            // A toast is up for its own time and touches no notification.
            let toast = |text: &str, long: bool| {
                serde_json::json!({"type":"toast","package":"test.app","app":"Test",
                    "text":text,"long":long,"user":0,"component":"test.app/.Main"})
            };
            quiet(&rx).await;
            let before = fs::read(&state).unwrap();
            frame(&socket, toast("Copied", false)).await;
            match timeout(rx.recv()).await.unwrap() {
                Observed::Posted(104, 0, body, actions, hints, 2000) => {
                    assert!(body.is_empty() && actions.is_empty());
                    let hint = |name| <&str>::try_from(hints.get(name).unwrap()).unwrap();
                    assert_eq!(hint("category"), "x-denial.toast");
                    assert_eq!(hint("x-denial-visibility"), "secret");
                    assert_eq!(hint("x-denial-group"), "toast");
                    assert!(hint("desktop-entry").starts_with("droidloom-"));
                    for name in ["transient", "suppress-sound"] {
                        assert!(bool::try_from(hints.get(name).unwrap()).unwrap());
                    }
                }
                other => panic!("{other:?}"),
            }
            // The next one takes its place, Android takes that one back once.
            frame(&socket, toast("Copied again", true)).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Posted(104, 104, _, _, _, 3500)
            ));
            frame(&socket, serde_json::json!({"type":"toast_hide"})).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Closed(104)
            ));
            frame(&socket, serde_json::json!({"type":"toast_hide"})).await;
            quiet(&rx).await;
            // One without words is lost, and the connection stays.
            frame(&socket, toast("", false)).await;
            quiet(&rx).await;
            // The desktop took one down by itself: nothing is left to hide.
            frame(&socket, toast("Gone", false)).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Posted(105, 0, ..)
            ));
            server
                .emit_signal(
                    None::<&str>,
                    PATH,
                    NAME,
                    "NotificationClosed",
                    &(105u32, 1u32),
                )
                .await
                .unwrap();
            async_io::Timer::after(Duration::from_millis(100)).await;
            frame(&socket, serde_json::json!({"type":"toast_hide"})).await;
            quiet(&rx).await;
            assert_eq!(fs::read(&state).unwrap(), before);
            server.release_name(NAME).await.unwrap();
            let replacement = zbus::connection::Builder::address(address.trim())
                .unwrap()
                .name(NAME)
                .unwrap()
                .serve_at(
                    PATH,
                    Server {
                        next: Arc::new(AtomicU32::new(200)),
                        events: tx,
                    },
                )
                .unwrap()
                .build()
                .await
                .unwrap();
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Posted(200, 0, ..)
            ));
            replacement
                .emit_signal(
                    None::<&str>,
                    PATH,
                    NAME,
                    "ActionInvoked",
                    &(200u32, "default"),
                )
                .await
                .unwrap();
            assert_eq!(reply(&socket).await["action"], "default");
            // Android's serial-console notice is ongoing and not clearable, but its
            // desktop popup must still use the desktop's ordinary timeout.
            let mut ongoing = note("ongoing-v6");
            ongoing.ongoing = true;
            ongoing.clearable = false;
            ongoing.urgency = 0;
            snapshot(&socket, &[ongoing.clone()]).await;
            match timeout(rx.recv()).await.unwrap() {
                Observed::Posted(200, 200, _, _, hints, expire_timeout) => {
                    assert_eq!(expire_timeout, -1);
                    assert!(bool::try_from(hints.get("resident").unwrap()).unwrap());
                }
                other => panic!("{other:?}"),
            }
            replacement
                .emit_signal(
                    None::<&str>,
                    PATH,
                    NAME,
                    "NotificationClosed",
                    &(200u32, 1u32),
                )
                .await
                .unwrap();
            snapshot(&socket, &[ongoing]).await;
            quiet(&rx).await;
            // An unrelated snapshot does not replay the expired ongoing popup.
            // Nor does expiry produce an Android cancellation command.
            let mut byte = [0];
            future::race(
                async {
                    panic!(
                        "unexpected Android command: {:?}",
                        (&socket).read(&mut byte).await
                    )
                },
                async {
                    async_io::Timer::after(Duration::from_millis(100)).await;
                },
            )
            .await;
            // An update outside the limits takes the outdated card down, and
            // the connection goes on.
            let mut n = note("v7");
            let post = |n: &Note| serde_json::json!({"type":"post","notification":n});
            frame(&socket, post(&n)).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Posted(201, 0, ..)
            ));
            n.version = "v8".into();
            n.category = "\u{fc}".repeat(65);
            frame(&socket, post(&n)).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Closed(201)
            ));
            n.version = "v9".into();
            n.category.clear();
            snapshot(&socket, &[n]).await;
            assert!(matches!(
                timeout(rx.recv()).await.unwrap(),
                Observed::Posted(202, 0, ..)
            ));
        };
        future::race(
            async {
                bridge.await.unwrap();
                panic!("bridge stopped")
            },
            checks,
        )
        .await;
    });
}
#[test]
fn rejects_unbounded_or_invalid_frames() {
    let (a, _b) = UnixStream::pair().unwrap();
    let mut peer = Peer {
        socket: Async::new(a).unwrap(),
        buffer: vec![],
        hello: false,
        snapshot: None,
        known: BTreeMap::new(),
        synced: false,
        skipped: false,
    };
    assert!(
        peer.ingest(&((MAX_FRAME + 1) as u32).to_be_bytes())
            .is_err()
    );
    let mut n = note("v1");
    assert!(n.valid());
    n.icon.push('0');
    assert!(!n.valid());
    n.icon.clear();
    n.component = "other.app/.Main".into();
    assert!(!n.valid());
    n.component = "test.app/.Main".into();
    assert!(n.valid());
    n.actions[0].key = "arbitrary-intent".into();
    assert!(!n.valid());
}

#[test]
fn deltas_require_sync_and_stale_removal_cannot_delete_newer_versions() {
    fn encoded(value: serde_json::Value) -> Vec<u8> {
        let bytes = serde_json::to_vec(&value).unwrap();
        let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();
        frame.extend(bytes);
        frame
    }
    let (socket, _other) = UnixStream::pair().unwrap();
    let mut peer = Peer {
        socket: Async::new(socket).unwrap(),
        buffer: vec![],
        hello: false,
        snapshot: None,
        known: BTreeMap::new(),
        synced: false,
        skipped: false,
    };
    peer.ingest(&encoded(serde_json::json!({"type":"hello","abi":3})))
        .unwrap();
    assert!(
        peer.ingest(&encoded(
            serde_json::json!({"type":"post","notification":note("v1")})
        ))
        .is_err()
    );
    peer.ingest(&encoded(serde_json::json!({"type":"begin"})))
        .unwrap();
    peer.ingest(&encoded(
        serde_json::json!({"type":"post","notification":note("v1")}),
    ))
    .unwrap();
    assert!(matches!(
        peer.ingest(&encoded(serde_json::json!({"type":"end"})))
            .unwrap()
            .as_slice(),
        [Update::Snapshot(_)]
    ));
    let key = note("v1").key;
    let updates = peer
        .ingest(&encoded(
            serde_json::json!({"type":"post","notification":note("v2")}),
        ))
        .unwrap();
    assert!(matches!(updates.as_slice(), [Update::Post(n)] if n.version == "v2"));
    assert!(
        peer.ingest(&encoded(
            serde_json::json!({"type":"remove","key":key,"version":"v1"})
        ))
        .unwrap()
        .is_empty()
    );
    assert_eq!(peer.known.get(&key).unwrap(), "v2");
    let update = encoded(serde_json::json!({"type":"remove","key":key,"version":"v2"}));
    for byte in &update[..update.len() - 1] {
        assert!(peer.ingest(&[*byte]).unwrap().is_empty());
    }
    assert!(matches!(
        peer.ingest(&update[update.len() - 1..]).unwrap().as_slice(),
        [Update::Remove { .. }]
    ));
    assert!(peer.known.is_empty());
    for index in 0..MAX_ACTIVE {
        let mut n = note("v1");
        n.key = format!("note-{index}");
        n.icon.clear();
        peer.ingest(&encoded(
            serde_json::json!({"type":"post","notification":n}),
        ))
        .unwrap();
    }
    assert_eq!(peer.known.len(), MAX_ACTIVE);
    // SystemUI retires the evicted entry first when replacing a full set.
    peer.ingest(&encoded(
        serde_json::json!({"type":"remove","key":"note-0","version":"v1"}),
    ))
    .unwrap();
    let mut replacement = note("v1");
    replacement.key = "replacement".into();
    replacement.icon.clear();
    peer.ingest(&encoded(
        serde_json::json!({"type":"post","notification":replacement}),
    ))
    .unwrap();
    assert_eq!(peer.known.len(), MAX_ACTIVE);
    replacement.key = "overflow".into();
    assert!(
        peer.ingest(&encoded(
            serde_json::json!({"type":"post","notification":replacement})
        ))
        .is_err()
    );
}

#[test]
fn launcher_activity_names_the_droidloom_desktop_entry_and_groups_cross() {
    let mut n = note("v1");
    n.component = "test.app/test.app.Main".into();
    n.icon.clear();
    n.large_icon = "ff".repeat(96 * 96 * 4);
    n.group = "0|test.app|g:chat".into();
    n.summary = true;
    n.progress = 40;
    n.clearable = false;
    n.messages = vec![ChatMessage {
        sender: "Ada".into(),
        text: "Hi".into(),
    }];
    assert!(n.valid());
    let (name, hints) = notify_hints(&n, false);
    assert_eq!(name, "");
    assert_eq!(
        <&str>::try_from(hints.get("desktop-entry").unwrap()).unwrap(),
        format!(
            "droidloom-{}",
            droidloom_contracts::applications::application_id(0, "test.app/test.app.Main")
        )
    );
    assert_eq!(
        <&str>::try_from(hints.get("x-denial-group").unwrap()).unwrap(),
        "0|test.app|g:chat"
    );
    assert!(bool::try_from(hints.get("x-denial-group-summary").unwrap()).unwrap());
    assert_eq!(i32::try_from(hints.get("value").unwrap()).unwrap(), 40);
    assert!(hints.contains_key("image-data"));
    assert!(hints.contains_key("x-denial-messages"));
    assert!(!bool::try_from(hints.get("x-denial-clearable").unwrap()).unwrap());
}
#[test]
fn transient_notices_reach_the_host_as_transient() {
    let mut n = note("v1");
    assert!(!bool::try_from(notify_hints(&n, false).1.get("transient").unwrap()).unwrap());
    n.transient = true;
    let (_, hints) = notify_hints(&n, false);
    assert!(bool::try_from(hints.get("transient").unwrap()).unwrap());
    assert!(bool::try_from(hints.get("x-denial-alert").unwrap()).unwrap());
    // Older SystemUI builds send no transient field.
    let mut old = serde_json::to_value(note("v1")).unwrap();
    old.as_object_mut().unwrap().remove("transient");
    assert!(!serde_json::from_value::<Note>(old).unwrap().transient);
}

fn hint<'a>(hints: &'a HashMap<&'static str, Value<'_>>, name: &str) -> Option<&'a str> {
    hints
        .get(name)
        .map(|value| <&str>::try_from(value).unwrap())
}
#[test]
fn a_ringing_call_is_a_critical_banner_and_one_going_on_is_history() {
    // As Android sends an incoming call: ongoing, not clearable, `call`.
    let mut n = note("v1");
    n.category = "call".into();
    n.ongoing = true;
    n.clearable = false;
    n.ringing = Some(Ringing::Call);
    let flag = |hints: &HashMap<&'static str, Value<'_>>, name: &str| {
        bool::try_from(hints.get(name).unwrap()).unwrap()
    };
    let (_, hints) = notify_hints(&n, false);
    assert_eq!(hint(&hints, "category"), Some("call.incoming"));
    assert_eq!(u8::try_from(hints.get("urgency").unwrap()).unwrap(), 2);
    assert!(!flag(&hints, "resident") && !flag(&hints, "transient"));
    assert!(flag(&hints, "x-denial-alert"));
    // An update while it rings leaves the banner as the user has it, and a
    // desktop that comes back shows it again.
    n.alert = false;
    assert!(!flag(&notify_hints(&n, false).1, "x-denial-alert"));
    assert!(flag(&notify_hints(&n, true).1, "x-denial-alert"));
    n.ringing = Some(Ringing::Alarm);
    assert_eq!(
        hint(&notify_hints(&n, false).1, "category"),
        Some("alarm.ringing")
    );
    // Taken, it goes on: the same notification without the ringing.
    n.ringing = None;
    let (_, hints) = notify_hints(&n, true);
    assert_eq!(hint(&hints, "category"), Some("call"));
    assert_eq!(u8::try_from(hints.get("urgency").unwrap()).unwrap(), 1);
    assert!(flag(&hints, "resident") && !flag(&hints, "x-denial-alert"));
}
#[test]
fn an_app_cannot_name_a_category_that_only_the_host_gives() {
    let mut n = note("v1");
    for category in ["call.incoming", "alarm.ringing", "x-denial.toast"] {
        n.category = category.into();
        assert_eq!(hint(&notify_hints(&n, false).1, "category"), None);
    }
    for category in ["call", "alarm", "msg", "missed_call"] {
        n.category = category.into();
        assert_eq!(hint(&notify_hints(&n, false).1, "category"), Some(category));
    }
}
#[test]
fn what_android_hides_on_its_lock_screen_reaches_the_host() {
    let mut n = note("v1");
    assert_eq!(
        hint(&notify_hints(&n, false).1, "x-denial-visibility"),
        None
    );
    for (visibility, name) in [
        (Visibility::Private, "private"),
        (Visibility::Secret, "secret"),
    ] {
        n.visibility = Some(visibility);
        assert_eq!(
            hint(&notify_hints(&n, false).1, "x-denial-visibility"),
            Some(name)
        );
    }
    // A value this host does not know is refused, never taken for public.
    let mut unknown = serde_json::to_value(note("v1")).unwrap();
    unknown["visibility"] = "hidden".into();
    assert!(serde_json::from_value::<Note>(unknown).is_err());
}
#[test]
fn toasts_are_bounded_and_need_a_hello() {
    let toast = |package: &str, text: &str| {
        let value = serde_json::json!({"type":"toast","package":package,"app":"Test",
            "text":text,"long":false,"user":0,"component":""});
        let bytes = serde_json::to_vec(&value).unwrap();
        [&(bytes.len() as u32).to_be_bytes()[..], &bytes].concat()
    };
    let peer = |hello: bool| Peer {
        socket: Async::new(UnixStream::pair().unwrap().0).unwrap(),
        buffer: vec![],
        hello,
        snapshot: None,
        known: BTreeMap::new(),
        synced: false,
        skipped: false,
    };
    assert!(matches!(
        peer(true)
            .ingest(&toast("test.app", "Copied"))
            .unwrap()
            .as_slice(),
        [Update::Toast(t)] if t.text == "Copied"
    ));
    assert!(peer(false).ingest(&toast("test.app", "Copied")).is_err());
    // One outside the limits is not shown, and the connection stays.
    for (package, text) in [
        ("test.app", ""),
        ("test.app", &"x".repeat(5000)),
        ("test app/../x", "Copied"),
    ] {
        let mut peer = peer(true);
        assert!(peer.ingest(&toast(package, text)).unwrap().is_empty());
        assert_eq!(peer.ingest(&toast("test.app", "Copied")).unwrap().len(), 1);
    }
}
#[test]
fn a_notification_outside_the_limits_costs_only_itself() {
    let encoded = |value: serde_json::Value| {
        let bytes = serde_json::to_vec(&value).unwrap();
        [&(bytes.len() as u32).to_be_bytes()[..], &bytes].concat()
    };
    let post = |n: &Note| encoded(serde_json::json!({"type":"post","notification":n}));
    let mut peer = Peer {
        socket: Async::new(UnixStream::pair().unwrap().0).unwrap(),
        buffer: vec![],
        hello: false,
        snapshot: None,
        known: BTreeMap::new(),
        synced: false,
        skipped: false,
    };
    let mut bad = note("v1");
    bad.key = format!("0|test.app|{}", "x".repeat(2048));
    let mut good = note("v1");
    // As long as SystemUI lets them get, and more bytes than characters.
    good.category = "\u{fc}".repeat(64);
    good.group = "\u{4e16}".repeat(512);
    // Neither does it stand in for a hello or a snapshot.
    assert!(peer.ingest(&post(&bad)).is_err());
    peer.buffer.clear();
    peer.ingest(&encoded(serde_json::json!({"type":"hello","abi":3})))
        .unwrap();
    assert!(peer.ingest(&post(&bad)).is_err());
    peer.buffer.clear();
    let mut set = encoded(serde_json::json!({"type":"begin"}));
    set.extend(post(&bad));
    set.extend(post(&good));
    set.extend(encoded(serde_json::json!({"type":"end"})));
    assert!(matches!(
        peer.ingest(&set).unwrap().as_slice(),
        [Update::Snapshot(notes)] if notes.len() == 1 && notes.contains_key(&good.key)
    ));
    // Later ones, and the removal of one the host never took.
    assert!(peer.ingest(&post(&bad)).unwrap().is_empty());
    assert!(
        peer.ingest(&encoded(
            serde_json::json!({"type":"remove","key":bad.key,"version":"v1"})
        ))
        .unwrap()
        .is_empty()
    );
    // An update that cannot be shown retires the version that was.
    good.version = "v2".into();
    good.group.push('x');
    assert!(matches!(
        peer.ingest(&post(&good)).unwrap().as_slice(),
        [Update::Remove { key, version }] if *key == good.key && version == "v1"
    ));
    assert!(peer.known.is_empty());
    good.version = "v3".into();
    good.group.clear();
    assert!(matches!(
        peer.ingest(&post(&good)).unwrap().as_slice(),
        [Update::Post(n)] if n.version == "v3"
    ));
}
