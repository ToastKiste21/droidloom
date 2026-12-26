# Desktop integration

## Windows

`droidloomctl start` and `droidloomctl stop` control the complete runtime. The
catalog exports Android launcher activities, labels and icons as XDG desktop
applications. `droidloomctl applications` lists the catalog. Launching an app or
installing an APK starts a stopped Droidloom first.

The catalog subscribes to framework package/user/locale events. It snapshots on
connection and changes, fetches missing icons in batches, and blocks while idle.
Launch/setup/density requests call the existing system_server through native RPC,
without a task-launcher executable or per-request command/ART startup.

Desktop mode starts with a 480×800 logical window, constrained to available space,
and remembers app sizes. `droidloomctl start --mode mobile` fills current bounds.
Compositor sizes take precedence; restart preserves the mode. `window-mode`
supports per-app preferences. Android's privileged task-resize API updates task
configuration and crop. See [insets and resizing](contracts/navigation-insets.md).

Windows ask the compositor for its titlebar through xdg-decoration; a compositor
without it leaves them undecorated. The title is the app's launcher name and the
app id its package, which window rules and `StartupWMClass` match.

## Clipboard

The presenter exchanges clipboard changes with an adapter in Android SystemUI.
Text, links, HTML, encoded images and copied files are supported when applications
accept the format. Android content URIs use a scoped provider, not Linux paths.

The host prefers ext-data-control, supports wlr-data-control and falls back to
core Wayland clipboard access. The core path needs keyboard focus and an input
serial for selection writes; background synchronization depends on compositor
capabilities. Transfers are bounded, generation tracked and kept out of logs.
Primary selection is separate.

A clip an Android app marks as sensitive (`ClipDescription.EXTRA_IS_SENSITIVE`,
as password managers do) is offered with the extra type
`x-kde-passwordManagerHint`, whose content is `secret`. Clipboard histories that
know it, such as Klipper, do not keep such a clip. Pasting works as usual. In the
other direction that type, `application/x-password` or
`org.freedesktop.portal.secret` on a desktop clip tells SystemUI that it is
sensitive.

## Notifications

A SystemUI listener forwards Android notifications to the presenter's desktop
`org.freedesktop.Notifications` D-Bus client. Application name, title, body, icon
and urgency are mapped where supported. Default clicks and supported actions
invoke Android PendingIntents. Explicit desktop dismissals cancel dismissible
Android notifications; popup expiry does not cancel them.

Reconnects reconcile active notifications with a full snapshot. Subsequent
updates send only changed posts and versioned removals, avoiding repeated icon
encoding for unchanged entries. No extra persistent host daemon or
compositor extension is needed. Inline replies and custom Android layouts are
outside the current mapping.

A notification or toast outside the limits, such as one with a tag of several
kilobytes, is left out, and an earlier version of it is taken down. The others
are not affected. Only a broken record or a wrong order ends the connection.

A call or an alarm that rings has urgency 2 and the category `call.incoming` or
`alarm.ringing`. `resident` and `transient` are false and it does not expire, so
the desktop shows it until it is answered or taken back. It rings when the app
posted it with a high importance and either as an incoming `CallStyle` or with a
full-screen intent, and Android's do not disturb lets it through. A call that
goes on is an ordinary resident notification again, with the category `call`.
An app that names one of these two categories or an `x-denial.` one itself gets
none.

`x-denial-visibility` (string) says what Android would hide on its lock screen:

- `secret`: the notification must not appear there at all. The app or the
  notification channel asks for it (`VISIBILITY_SECRET`).
- `private`: that there is one may appear, its title, text and image may not.
  The user hides content on the lock screen in Android, for all or the channel.

Without the hint Android sets no limit of its own. Most apps leave Android's
default, `VISIBILITY_PRIVATE`; it counts only once the user hides content. The
desktop decides what its lock screen shows and may always show less.

A text toast (`Toast.makeText`) is a notification with the category
`x-denial.toast`: the text is the summary, `transient` and `suppress-sound` are
true, `x-denial-visibility` is `secret`, and it expires after 2 or 3.5 seconds,
as on Android. The next one takes its place. Its `x-denial-group` is `toast`, so
it does not take down the banner of a call or message of the same app. While the
host is locked Android shows none. Toasts are kept in no state file and no log.

## Suspend

On a computer only Android alarm clocks (`AlarmManager.setAlarmClock`) wake the
host from suspend. Every other Android alarm waits until the computer is awake.
Phones and tablets keep Android's own behaviour: they wake with a dark screen and
suspend again. The host's chassis decides, as `hostnamectl chassis` shows it.

## Time zone

Android keeps the host's time zone: `droidloomd` sets it once Android answers
and again whenever `/etc/localtime` changes, as `timedatectl set-timezone` does
it. Android's own time zone setting stays automatic.

## Links

A web link opened in an Android app goes to the Android app that owns it, as
Android decides it. Every other web link opens in the Android browser, or, when
no Android browser is installed, in the host's default browser through the
desktop portal.

A link with an app's own scheme, such as `tg:` or a sign-in's return address,
leads from the host back to the Android app. The app's desktop entry names these
schemes, except those an application of the host already opens. By hand:
`droidloomctl launch PACKAGE LINK`.

## Media players

Each active Android media session is an MPRIS player on the session bus,
`org.mpris.MediaPlayer2.droidloom_<package>` with the package's dots as
underscores; a second session of one app adds `.instance<ID>`. A SystemUI
listener sends the session's state and metadata to the presenter whenever
they change: title, artist, album, length, playback status, position and
the transport actions the app offers. Artwork goes to
`$XDG_RUNTIME_DIR/droidloom/media/` as JPEG at most 512 px, named afresh
for each change because clients cache artwork by URL. `DesktopEntry` names
the app's Droidloom desktop entry, so panels show its icon.

Play, pause, next, previous, seek, set position and raise run through the
session's own transport controls; `Stop` pauses an app that offers no stop.
`Position` moves on from the last reported one while playing, and a jump
emits `Seeked`. A session that never played and has no title is not shown,
and a player's name goes away with its session and whenever Android
disconnects. Volume stays with the host output (`Volume` reads 1.0); loop,
shuffle and track lists are not mapped. While the presenter holds a
session as a player, the app's media notification for that session is not
forwarded: the desktop's media controls stand in for it, as Android's own
media player does. It comes back when the player goes.

## Apps that check the hardware by name

Some apps check the chip or the GPU driver by name before turning on a
feature, as Wuthering Waves does for Qualcomm frame generation. Android keeps
the stock names in persistent properties and copies them at every Droidloom
start: `persist.vendor.droidloom.soc_model` becomes `ro.soc.model`, and
`persist.vendor.droidloom.angle.gl_renderer` and `.angle.gl_version` become
ANGLE's GL_RENDERER and GL_VERSION. Set them once inside Android with
`setprop`; they take effect at the next start. ANGLE's strings reach only apps
that run on ANGLE.

## Diagnostics

As the desktop user, without sudo:

```console
droidloomctl crashes
droidloomctl crashes com.whatsapp
droidloomctl logs com.whatsapp -n 500
droidloomctl logs -n 1000
droidloomctl --json crashes > crash-report.json
```

These read snapshots without starting or restarting Android, including during
incomplete boot. Package logs use Android UIDs, so shared-UID packages share logs.
Crash reports include recorded exits and the global crash buffer; ordinary exits
can appear too. Output is bounded and truncation is marked. Save reports before
restarting Android, which clears logcat buffers.

For read-only host prerequisite diagnosis:

```console
cargo run --locked -j 1 -p droidloom-doctor -- --format json --pretty
```

The doctor reads kernel/runtime metadata without opening DRM or Binder devices,
creating namespaces, mounting filesystems or changing host state. Exit status is
0 for satisfied prerequisites, 2 for missing or unproven requirements, and 1 for
a tool failure. It does not prove that an app will render correctly.

Launch diagnostics include `droidloom-launch-host-timing` from the supervisor.
This measures readiness and the framework launch/publication request, rather
than click-to-first-frame latency. Task identity comes directly from
ActivityTaskManager; launcher discovery timing is removed. Android
policy setup is cached per user and framework process lifetime; framework
restart, PID reuse or incomplete setup invalidates the cache.

## Current limitations

The pacman packages are built for x86_64 and aarch64. Open a standalone APK in your file manager to install it, or use
`droidloomctl install /path/to/application.apk`.

For apps needing explicit activity selection, use
`droidloomctl launch PACKAGE --component PACKAGE/ACTIVITY`.
Clipboard support depends on compositor and receiving-app capabilities; text
input does not export surrounding text or cursor geometry. Shared-kernel
isolation is described in the [security requirements](threat-model-v2.md).
