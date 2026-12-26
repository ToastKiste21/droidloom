# Runtime and namespace layout v1

This is the construction contract for the Rust `droidloomd`. The supervisor
implements the fail-closed transaction, emits the complete typed Linux
construction/reverse-teardown plan, and provides the executable Android
cell path. `droidloomd` retains the exact namespace child handle while
`droidloomctl` supplies idempotent lifecycle operations. Production user-ID
mapping, cgroup limits, general seccomp sandboxing, and complete packaging hardening remain later
work; the executable path does not claim those unfinished isolation layers.

## Intended production identity

The mapping below is a design requirement, not an implemented preview guarantee.

One cell exists for one logged-in host UID. Its stable ID is `u<host-uid>`.
Android UID/GID `0..99999` maps one-to-one onto a dedicated contiguous
subordinate host range of at least 100,000 IDs. Android root is therefore an
unprivileged subordinate host ID, never host root or the interactive host UID.
Ranges must not overlap another allocation or cell.

## Namespaces

The cell receives new user, PID, mount, IPC, UTS, network, and cgroup
namespaces. Android `init` becomes PID 1 only inside the PID namespace. The
supervisor keeps a pidfd and host-side cgroup handle; process names and PID
scans are never lifecycle authority.

## Mount tree

| Cell path | Source/ownership | Required flags |
| --- | --- | --- |
| `/system` | activated package artifact | read-only, nodev |
| `/system/bin/init` | optional package-owned compatibility binary over the activated base | read-only, nosuid, nodev, executable |
| immutable partition file override | optional package-owned compatibility file at its original Android path | read-only, nosuid, nodev, executable mappings allowed |
| `/vendor` | activated package artifact | read-only, nodev |
| `/product` | activated package artifact | read-only, nodev |
| `/data` | direct host `data_dir/data` directory | read-write, nodev, nosuid |
| `/metadata` | direct host `data_dir/metadata` directory | read-write, nodev, nosuid |
| `/data/media/0/<collection>` | explicitly configured host-user directory | read-write idmapped bind, nodev, nosuid, noexec |
| `/proc` | private procfs | nosuid, nodev, noexec, hide host processes |
| `/sys` | minimal read-only projection/synthetic tree | read-only, nosuid, nodev, noexec |
| `/dev` | private tmpfs | nosuid, strict modes |
| `/dev/input` | empty private tmpfs; host owns physical input | read-only, nosuid, nodev, noexec |
| `/dev/pts` | private devpts | nosuid, noexec, newinstance |
| `/dev/binderfs` | private binderfs | three named devices only |

Host hotplug uevents can reach Android even with synthetic sysfs. The sealed
`/dev/input` mount prevents ueventd from recreating physical keyboard/mouse nodes
that would bypass Wayland focus and duplicate forwarded input. The synthetic
Host Keyboard and targeted input protocol do not use evdev nodes. Game
controllers are the one evdev input Android reads: the presenter opens each
controller node with the session's access and passes the descriptor over the
input socket, so none appears under `/dev/input`. Their input reaches only the
task holding the host's keyboard focus.

The Droidloom system-server policy is a paired file override:
`/system/framework/services.jar` supplies the Java `WindowManagerPolicy` adapter,
and `/system/lib64/libinputflinger.so` includes its in-process Rust engine alongside
the existing Droidloom native input integration.
`/system/lib64/libgui.so` is overlaid with SurfaceFlinger: frame lanes
change both ends, and every app process loads the overlay. Its classes keep the
platform's layout.
Both replace existing regular partition files through the normal override
mechanism. No new file is created in the immutable system image.
Each base odex records the checksums of the jars loaded before it, so ART would
reject the base's precompiled code for services.jar and every system-server jar
after it. Bundle staging compiles those jars again with a host `dex2oat` built
from the base's own source, against the base boot image and with the context,
compiler filter, profile and app image the base used for each. The result, with
the base's other oat files unchanged, replaces `/system/framework/oat/<isa>`. The package
must contain window-policy ABI 1 metadata in both compiled artifacts; native
architecture must match the cell, and JNI checks the ABI again before WMS starts.
The framework task backend additionally requires task-backend ABI 6 metadata
in services, InputFlinger and Composer. Native input ABI 2
pairs services, InputFlinger and Composer; host channels ABI 1 pairs services,
SystemUI, IME and the presenter. The standalone input support process and its
artifacts are retired. The catalog adapter lives in services.jar; the separate
task launcher, its shared library and application-catalog JAR are also retired.
Task discovery and host focus/resize/close run inside
ActivityTaskManager/WindowManager. A dedicated command subscription reuses the
existing privileged Composer endpoint; object and task-incarnation validation
prevents stale commands from affecting a reused task ID.

The audio client override at `/system/lib64/libaudiobase.so` keeps the minimum
playback queue at two mixer periods when `ro.hardware=droidloom`. PipeWire owns
device buffering; duplicating its latency in each app queue adds avoidable delay.
This changes no native ABI, output-latency reports or presentation timestamps.
Explicitly requested larger app buffers are preserved.

An optional `gapps_dir` in the root-owned cell specification selects a derived
`product`/`system_ext` image pair before Android init starts. `system` and `vendor`
retain their normal sources. The add-on manifest binds all three base partitions
and both derived outputs to exact hashes, Android SDK and native architecture.
Its files and ancestors must be root-owned, without symlinks or group/other write
access. Missing or mismatched selected images fail startup. Omission uses the
base images; installing the optional package does not edit the specification.
Read-only Android image mounts detect raw ext4 or EROFS from the filesystem
magic, including the selected add-on images.

The first GApps activation refuses already initialized Android data. A marker
inside the cell-owned data directory records selected packages, signers and manifest
identity. Changing signers/selection or disabling the add-on requires fresh data
or a suitable backup; images alone cannot roll back Google updates in `/data`.
Manifest changes invalidate only the selected Google applications' parser cache.
The runtime never deletes accounts or installed app updates as a side effect.

The supervisor builds the complete tree before exec. Writable Android state is
bind-mounted from root-private host directories, sharing host capacity without
loop images. A mandatory inherited seccomp filter blocks filesystem-wide
shutdown/freeze/trim, quota operations, ext4 resize/tuning, ordinary superblock
remounts and fsconfig reconfiguration. Bind remounts and per-file operations
remain available. It covers native and compat ABIs and fails startup if it
cannot be installed. The preview still retains capabilities needed by Android
APEX/FUSE setup; this targeted guard is not a complete privileged-container
sandbox. Explicit shared-storage collections remain idmapped host directories.
They map the host UID to MediaProvider's recorded app UID and the host
GID to Android `media_rw`, and are mounted
`nodev,nosuid,noexec`, and placed behind Android's ordinary emulated-storage
service rather than exposed as Android system state.

The host kernel must provide FUSE. The packaged `vold` recursively binds its
MediaProvider lower view so configured collection submounts remain visible;
both volume teardown paths detach the whole lower tree. A non-recursive bind
exposes the underlying empty mountpoint instead of the host collection.
The supervisor reads MediaProvider's UID from the data directory's
`/data/system/packages.list`; it never guesses an app UID. Android writes that
list on its first start, so the collections join the running cell: once the list
exists and Android has made `/data/media/0`, `droidloomd` runs the supervisor's
private `development-share` step. It makes each idmapped mount detached on the
host, enters Android init's mount namespace, checks that `/data/media/0` there
is the data directory's own folder, and attaches the mounts below it. On
initialized storage this happens as Android init starts; on new storage during
its first start. Android makes `/data` a shared mount, so a collection attached
after vold's lower view or an app's namespace exists still reaches them; when
the lower view was already there, `droidloomd` asks MediaProvider to rescan the
collections. The test collection uses setgid directory inheritance so
Android-created files retain the mapped host group. MediaProvider's primary GID
is also mapped to a reserved subordinate host GID, satisfying Linux's
creator-credential checks before setgid inheritance. The temporary mapping
helper exits once the mounts are made; they retain the kernel's mapping
reference.

## Device allowlist

The initial device set is null, zero, full, random, urandom, tty/ptmx/devpts,
the standard FUSE node used by Android's private emulated-storage mount, the TUN
node behind Android's VPN apps, ashmem only if an AOSP compatibility audit still
requires it, the three private Binder devices, and exactly one configured DRM
render node. No `card*`, KMS, physical input, framebuffer, camera, media, USB,
Bluetooth, modem, block, raw memory, or host control node is allowed. The
synthetic sysfs exposes the otherwise-empty fusectl mount point but no host FUSE
connections. It also projects a read-only allowlist of battery and charger
status attributes from host power-supply sysfs. This lets Android schedule
charging-only maintenance against the real power source without exposing
power-supply controls or device links.

`/dev/tun` (10,200) is there for Android's VPN apps, mode 0660 and owned by
`system:vpn` as Android's own `ueventd.rc` has it; Android's init links
`/dev/net/tun` to it. Apps cannot open it: `system_server` does for the VPN the
person allowed. An interface belongs to the network namespace the node was
opened in, so a VPN in Android covers Android's network alone, never the host's,
and creating one needs `CAP_NET_ADMIN` over that namespace. A node that cannot
be made does not keep Android from starting.

NFC is off until the host has the file `/etc/droidloom/nfc`. With it, a host
whose driver offers an ST21NFC controller as `/dev/st21nfc` when Android starts
gets that one node in the cell, mode 0600 and owned by Android's `nfc`
user, for the ST NFC HAL. The supervisor then also binds a file over the image's
empty `/vendor/etc/permissions/droidloom-nfc.xml` that declares
`android.hardware.nfc` and `android.hardware.nfc.any`, and
`android.hardware.nfc.hce` where the host has
`/etc/droidloom/nfc-card-emulation`. Without that feature the HAL also keeps the
controller from listening as a card, which Android's stack asks for regardless.
Without the node Android declares no NFC and runs no NFC process. Neither step
can keep Android from starting. The node speaks NCI to the controller, so the
host's driver has to refuse the commands that write its firmware or stored
settings; the HAL's build never sends them. Android polls for tags only while
its screen, which follows the host's, is on and unlocked.

A runtime package may bring a newer build of the HAL's library
`/vendor/lib64/nfc_nci.st21nfc.default.so` than the image it depends on has, as
`/usr/lib/droidloom/nfc/SHA256.so`, named by the SHA-256 of the image's. With a
controller the supervisor binds it over the image's, read-only, if that is the
very file it was made for. Otherwise, or when that fails, the image's stays.

After a card that no app takes, Android's NFC service stops the search for a
while. With a controller `droidloomd` shortens that at each start of Android,
from 2 s to 400 ms for the first 20 cards after the screen turned on and from
10 s to 2 s for those after them: `unknown_tag_polling_delay` (400),
`unknown_tag_polling_delay_count_max` (20) and `unknown_tag_polling_delay_long`
(2000) in `DeviceConfig`'s namespace `nfc`. Android keeps them, and the service
reads them when it starts, so they may first count from the start after.

The cell has no recovery system and no bootloader message block, so Android
cannot erase itself. It does not try either: `droidloom-framework.rc` turns off
RescueParty, which would restart Android and then ask for a factory reset when
a system process keeps crashing.

## Host paths

- package-owned: `/usr/lib/droidloom`, `/usr/bin/droidloom-*`, and
  `/usr/share/droidloom`;
- ephemeral: `/run/droidloom/cells/u<uid>` and the user's mode-0700 runtime
  directory socket endpoint;
- system state: `/var/lib/droidloom/images` and activation metadata;
- per-user Android data: a platform-owned parent containing `data` and
  `metadata` directories, retained on normal package removal and deleted only by
  explicit wipe; the containing host filesystem is never exposed to Android.
- per-user shared storage: an explicit allowlist of host-owned directories,
  each mapped to one top-level collection below `/storage/emulated/0`; an
  omitted list exposes no host directory. With `share_user_folders`, which the
  recipes set, the desktop user's Downloads, Pictures, Documents, Music and
  Videos (as `~/.config/user-dirs.dirs` names them, else those names below the
  home) become Android's Download, Pictures, Documents, Music and Movies. They
  are found at each start; a folder is shared while it is a real directory
  owned by the user and the user's primary group, and gets the setgid bit
  before the cell starts. Android keeps its own folder for the others.
  Host writes to shared folders bypass MediaProvider's FUSE layer, so while
  the cell runs `droidloomd` watches them with inotify and sends each changed
  path, batched after 250 ms of quiet, to the framework's control socket;
  system_server asks MediaProvider to scan it, which indexes a new file and
  drops a removed one.
- per-user application integration: managed `.desktop` files below
  `$XDG_DATA_HOME/applications` with `droidloom-` names, rendered icons below the user's
  hicolor icon tree, and reconciliation state below `$XDG_STATE_HOME/droidloom`.
  Only the unprivileged user service writes these paths.
- per-user window policy: user-selected initial geometry at
  `$XDG_CONFIG_HOME/droidloom/window-policy-v1.json` and automatically
  remembered stable sizes at
  `$XDG_STATE_HOME/droidloom/window-sizes-v1.json`. Only the unprivileged
  presenter and CLI read or write these bounded, versioned documents.

No source-checkout path may appear in a runtime mount or unit.
When selected, `android_init` must be a normalized absolute path to a regular,
executable package-owned file. The supervisor bind-mounts it read-only over the
immutable base's `/system/bin/init`; omitting it retains the base init.
Each `android_file_overrides` entry names a normalized absolute package-owned
regular file or directory and a unique normalized target below `/system`,
`/system_ext`, `/product`, or `/vendor`. Targets must already exist in the
mounted partition as the same kind, and are bind-mounted read-only with
executable mappings allowed.
`/system/bin/init` remains reserved for the separately validated
`android_init` field.
Each `android_runtime_directories` entry names a normalized, package-owned host
directory and a unique, non-overlapping target below the cell-private
`/droidloom` tree. The supervisor creates the target before entering Android
and bind-mounts the directory read-only with device and setuid semantics
disabled. These projections may contain executable compatibility helpers, but
they are not Android-writable storage and cannot target `/system`, `/vendor`,
`/data`, or another Android namespace.

## Private haptics, camera, fingerprint, location, sensor, infrared, Bluetooth and NFC endpoints (DLDEV001)

The user `droidloom-devices.socket` unit owns `%t/droidloom/haptics.sock`,
`%t/droidloom/camera.sock`, `%t/droidloom/fingerprint.sock`,
`%t/droidloom/location.sock`, `%t/droidloom/sensors.sock`,
`%t/droidloom/infrared.sock`, `%t/droidloom/bluetooth.sock` and
`%t/droidloom/nfc.sock` under the same mode-0700 runtime directory. The
supervisor may bind only those inodes at
`/dev/socket/droidloom/haptics`, `/dev/socket/droidloom/camera`,
`/dev/socket/droidloom/fingerprint`, `/dev/socket/droidloom/location`,
`/dev/socket/droidloom/sensors`, `/dev/socket/droidloom/infrared`,
`/dev/socket/droidloom/bluetooth` and `/dev/socket/droidloom/nfc`. One broker,
`droidloom-devices`, runs as the host user and serves all eight; it
authenticates the kernel-mapped UID of the vibrator HAL (system, 1000), the
camera provider (cameraserver, 1047), the authentication service (root, 0), the
GNSS HAL (gps, 1021), the sensors HAL (system, 1000), the consumer IR HAL
(system, 1000), the Bluetooth HAL (bluetooth, 1002) and the NFC HAL (nfc, 1027)
on each.

Records carry `DLDEV001`, a kind and bounded fields. Haptics clients send
patterns of at most 64 steps and 30 seconds, which the broker plays through
hapticd on the system bus; a client that disconnects stops its pattern. Camera
clients list the host's cameras, watch the list (the broker sends it at once
and again on every change until the client closes), or ask for a braun
session. When braun's package is installed (its D-Bus activation file
`org.braun.service` exists), the cameras are braun's and a session is braun's
own descriptor, passed on as it is; the HAL then speaks braun's protocol
directly. Otherwise the cameras are the webcams the xdg-desktop-portal Camera
portal grants, and only while the user allows them: `{"webcams": true}` in
`$XDG_CONFIG_HOME/droidloom/camera-v1.json`, the Webcams switch in Droidloom's
window, read every few seconds. Without it the broker lists none and opens no
portal or PipeWire connection; turned off, it ends the open sessions with
braun's `Failed(0, ..)` and a watcher hears an empty list. Allowed, the
broker asks `AccessCamera`, opens the portal's PipeWire remote with
`OpenPipeWireRemote` and keeps it, and a session is one end of a socket pair
whose other end the broker serves in braun's protocol. Each
webcam is listed by its PipeWire `node.name`, as external unless libcamera
says front or back, at the mode it streams in: the largest frame up to
1920x1080 that runs at 24 Hz or more, then the fastest up to 30 Hz, then the
format cheapest to turn into BGRA (BGRx, RGBx, NV12, I420, YUY2, UYVY, then
MJPEG). Its frames are read in place from PipeWire's buffers and written once,
as BGRA, into braun's preview slots; a photo is the next frame as JPEG. A
webcam unplugged ends its open session with braun's `Failed(0, ..)`.
Fingerprint clients ask for the reader and the user's
enrolled fingers, and start or cancel a verification. Where the compositor
offers `denial_fingerprint_verifier_v1` (Denial), the broker asks it: Denial
runs the reader, lights the panel and marks the sensor, and a pending
verification waits while the session is locked. Elsewhere the broker claims
fprintd's reader for each verification only, listens again after a no-match,
and stops and releases the reader however it ends. Without hapticd, a camera
or fprintd the broker reports no vibrator, no cameras and no reader.

Sensor clients ask for the host's motion sensors, then set the period of each
in one record; the broker sends readings until all are off or the connection
ends. It reads the accelerometer and gyroscope from the kernel's IIO
attributes, at most 100 times a second, and takes the magnetic field from
steinerd (`HasMagneticField`), which fits the phone's own field off it. Android
sees a sensor only when the host has it. Android's display never turns, so the
readings are along the axes of the picture, not of the phone: the presenter
writes whether the built-in panel is lit and its output's transform to
`%t/droidloom/display.state` (`on 90`), replacing the file on each change. The
broker reads nothing while the panel is dark, and spreads a turn over 200 ms
that the gyroscope reports too. There is no batching, no wake-up sensor and no
direct channel; Android derives gravity, linear acceleration and the rotation
vectors itself. Light and steps come from steinerd (`HasLight`, `HasSteps`)
and reach Android when they change; the steps go on being counted while the
panel is dark, as the chip does that by itself. Its own rotation of the display and turning the screen off on
its face are off, as they would read the accelerometer whenever it is lit.

Infrared clients send a carrier and at most 2000 light and dark times; the
broker writes them to the first `/dev/lirc*` of the host that can send, which
the user must be allowed to open, and answers once the signal is over. The
supervisor declares `android.hardware.consumerir` to Android only when the
host has such a device as the cell starts. It does the same for the features
of a flash light, a light sensor and a step counter, in one file over the
image's empty `android.hardware.droidloom_host_devices.xml`; the two sensors
also have to be steinerd's to offer.

The camera provider also asks for the host's flash light, the LEDs Denial's
tile drives, and sets its level, up to the LED's `max_brightness` and never as
a strobe. The light goes out with the connection that lit it and with the
broker. To Android it belongs to the first back camera, as a torch and at
photos that ask for a flash.

Bluetooth clients speak HCI to a controller that exists in the broker only.
The adapter stays BlueZ's, with the host's headset on it: a search for
low-energy devices is one of BlueZ's discovery sessions, a connection is made
by BlueZ, and Android's ATT requests are answered from the services BlueZ
read, with the handles they have over the air. There is no classic Bluetooth,
no sound, no advertising and no pairing by Android; a device that needs a
pairing is paired on the host. A device that plays the host's sound is not
connected for Android. What Android had connected is disconnected with its
link, what the host had connected is not. Nothing runs while Android's
Bluetooth is off, which it is until the user switches it on.

The NFC HAL says that a card came to the phone, on a connection it opens for
that and closes at once, and never waits for the broker. The record has no
fields: what card it is stays in Android. The HAL tells it from the kind of the
chip's messages (`st21nfc/include/card_arrival.h` in patch 0051): only for a
card the chip found while Android searches, not while the phone acts as one and
not for a reader's field. A card that stays is said once. Presence checks, a
reader app that starts over and Android's pauses between searches activate it
again and again; it counts as gone once the chip searched for a second in all
without finding one, or for 400 ms after such a pause. The broker then vibrates for 90 ms through hapticd, unless
the user turned that off (`set_nfc_vibration` below). Android's NFC service
vibrates for 200 ms itself when an app takes the card; the broker leaves out a
single vibration of that length in the two seconds after its own. It cannot
tell an app's own vibration for the card from any other, so that one plays as
well.

GNSS clients start and stop location. While started, the broker holds
dmail's `org.dmail.Location1.Start` on a private system-bus connection, so
the modem's engine runs only while Android navigates and stops when the
client, the broker or its connection goes. It sends the engine's state and
satellite counts on each change; every final fix: latitude, longitude,
horizontal accuracy (68%), ellipsoid altitude, speed and heading, and the
vertical, speed and heading accuracies where known, the fix's Unix time and
the satellites used; and the satellite list on each change, one entry for
each satellite and band, at most 128: system, number, band, carrier
frequency, C/N0, elevation, azimuth, and whether it is tracked, used and has
ephemeris and almanac. The host user needs dmail's group;
without dmail, or without access, the broker reports the engine unavailable.

The broker only runs the reader: the authentication service counts a match
once the supervisor, as root, has seen fprintd announce it on the system bus,
and passes it through `/dev/socket/droidloom-authentication` (root, 0600).

## Media volume and screen brightness

`droidloom-audio.socket` also owns `%t/droidloom/volume.sock`, and
`droidloom-devices.socket` `%t/droidloom/brightness.sock`. The supervisor
binds them at `/dev/socket/droidloom-framework-host/volume` and
`.../brightness`, where only `system_server` reaches them. It hands them to
SystemUI as host channels 4 and 5, connecting as itself, so each broker
authenticates system (1000). Records are DLDEV001; a level is 0 to 1.

Volume: the host mixer owns loudness. Android's volume curves play every
stream on its host output at full scale at every step but 0
(`audio_policy_volumes.xml`, speaker category, which the BUS output falls
in), so Android's music volume only moves the host's. SystemUI
sends each change of the music volume, with mute, to the broker, which sets
the default output's volume as pipewire-pulse does: on the card's active
route when the sink has one, else on the node. Levels are what host mixers
show, the cube root of the linear gain; the balance between channels stays.
The broker sends the output's level when SystemUI connects and on each change
made on the host, except the levels Android set in the last two seconds;
SystemUI makes it Android's music volume, at least step 1 for any level above
0, since step 0 is silence in Android. Android's own mute at step 0 is not
sent as the host's mute. The other streams' volumes (ring, alarms,
notifications) stay inside Android and only silence a stream at 0.

Brightness: the broker drives the backlight Denial does (a panel's own
before a platform or firmware one), writing sysfs when the user may and
otherwise logind's `SetBrightness` on the user's display session; it never
writes 0. It sends the backlight's level when SystemUI connects and after
writes it did not make (the kernel wakes a poll on `actual_brightness`), once
the level has stayed for 300 ms, so a fade is one record with its last level;
SystemUI makes it Android's brightness setting. While Android's display is
on, SystemUI sends Android's setting when an app changes it, and the level a
window asks for while it shows (`screenBrightness`, as video players set it).
When no window asks any more, or SystemUI goes, the broker puts back the
level before the first window's, unless something else wrote the backlight
meanwhile. Without a backlight the broker says so and Android's brightness
stays inside it.

## Credential prompts

Android never shows its own credential screen. An Android app that asks to
confirm the device credential gets the host user's screen lock. SystemUI
hands the prompt to `system_server`'s
`droidloom.credential` service, which accepts SystemUI alone and announces it
on `/dev/socket/droidloom-framework/credential-events` (system, 0600; root
peers only): each open prompt when the supervisor connects, then each new one
and each end, as a big-endian `u32` length and JSON (`{"ask":ID, "app",
"title", "description", "fingerprint"}` or `{"end":ID}`). `fingerprint` says
the prompt also takes the host's fingerprint: the sheet waits folded behind
it, and a matching finger ends the prompt. When the user turns from the
fingerprint to the sheet, the broker says so and the supervisor sends
framework operation 12; `system_server` presses Android's own button to the
device credential, and BiometricService stops the fingerprint.

Settings confirms through its own screens (`ConfirmLockPassword`,
`ConfirmLockPattern` and their internal activities), started by
`ChooseLockSettingsHelper`, which about thirty of its pages use, and by
`ConfirmDeviceCredentialActivity` where it does not use BiometricPrompt.
`ActivityStarter` hands those starts for user 0 to `DroidloomCredential`
while Droidloom manages the credential (`sys.droidloom.credential` is
`verified`): nothing starts, the same `ask` record goes to the supervisor
with an ID from 2^62 up, and once the host confirmed, `system_server`
verifies Droidloom's credential as the screen would have verified the typed
one and sends the screen's result to the caller. A check returns
`RESULT_OK`; a caller that asked for a Gatekeeper password handle
(`request_gk_pw_handle` with `return_credentials`: fingerprint and face
enrollment and settings) gets `gk_pw_handle`, and a forced verification with
`return_credentials` gets `hw_auth_token`. A caller that wants the credential
itself (`return_credentials` on a check, which only the screens that change
the lock ask for) gets `RESULT_CANCELED`: the credential never leaves
`system_server`. Remote lockscreen validation and the FRP and repair-mode
users keep Settings' screens. The screens that change the lock
(`ChooseLockGeneric` directly or as a SubSettings fragment,
`ChooseLockPassword`, `ChooseLockPattern`, and `SetNewPasswordActivity`, which
apps reach with `ACTION_SET_NEW_PASSWORD`) start nothing while the state is
`verified` or `none`; the caller gets `RESULT_CANCELED`, and a notification on
the `SECURITY` channel says that the Linux session's lock protects Android,
or that Android has no lock because the Linux account has no password.
Settings is left alone while the cell has a credential Droidloom did not set.

For each prompt the supervisor connects, as root, to the broker's fourth
socket, `%t/droidloom/credential.sock` in the same unit, after checking that
the socket and its peer are the cell owner's. The broker shows the
compositor's sheet (`denial_user_verifier_v1`) and passes what the user types
back. Other compositors lack the global: the broker answers
`CredentialNoSheet`, and the supervisor calls polkit's `CheckAuthorization`
for `org.droidloom.confirm-credential` (`auth_self` for active sessions,
`no` otherwise; `/usr/share/polkit-1/actions`) with user interaction, on
behalf of the broker's process (`unix-process` with its PID, start time and
UID). polkit takes the user's display session for that process, the
desktop's polkit agent asks for the user's own password, and polkit answers
root. The supervisor sets `polkit.message` to the app's name with markup
characters removed, and cancels the check when Android ends the prompt.
Subjects are processes, never sessions: polkit 127's rules engine aborts on a
`unix-session` subject. The supervisor checks the PIN with the gatekeeper provider that holds the lock
PIN (`/run/gatekeeper/worker.sock`, else `software.sock`), using the handle
in the user's Denial PIN record, and the password with PAM's `login` stack.
It answers with framework operation 11; `system_server` then attests a
confirmed prompt with Gatekeeper and Android's hidden credential for the
prompt's operation, as Android's credential screen would, and BiometricService
adds the token to Keystore. Neither the broker nor the compositor can confirm
a prompt.

## Authentication secrets

Android's system user is the host user in a cell, so what makes an Android
unlock or a fingerprint match stays with root:

- At each start the supervisor writes a fresh 32-byte key agreement key at
  `/dev/droidloom-agreement-key` (nobody, 0400). KeyMint and the
  authentication service derive their shared HMAC key from it.
- `packages.xml` in `/data/system` has two more copies than AOSP keeps:
  `.previous`, the list before the last write, and `.good`, the last one a boot
  read to its end. A copy that cannot be read is skipped and renamed to
  `.damaged` at the next write, never deleted. When none can be read,
  system_server ends the boot before its first scan and leaves
  `/data/system/droidloom-app-list-lost`. The supervisor then stops the cell.
- The supervisor keeps two generations of a complete `packages.xml` in
  `app-list` below the cell's data directory (root, 0700), taken once Android is
  ready and once it has ended, by a stop or on its own. Before a start it looks
  at Android's copies.
  When all are damaged, or the last start left `droidloom-app-list-lost`, it
  puts its own copy at `packages.xml.good`, the last one Android tries, each
  generation once. With nothing left to offer it refuses the start until the
  report is removed or other storage is in place.
- Apps and private app data the list does not name go to
  `/data/droidloom-set-aside` (`app`, `user/ID`, `user_de/ID`), never deleted.
- Before a stop the supervisor asks system_server to write its package lists
  (`WRITE_PENDING`, framework op 14) for up to 3 seconds. Once Android has
  ended, it takes its copy of the list and writes the storage to the disk
  (`syncfs`), and only then removes the cell's network and runtime directory: a
  failure there fails the stop, but costs no data. What the directory can hold
  is listed in `runtime_dir.rs`, which writers and the removal share.
- Android's hidden credential is `credential` in the cell's data directory
  (root, 0600), outside Android's storage. The supervisor moves one an earlier
  release left at `data/system/droidloom/credential` there, without following
  links, and gives it only to system_server (`CREDENTIAL`, framework op 10),
  with `"lock"`: whether the host user has a password. The supervisor reads
  the user's shadow entry through NSS (`getspnam_r`), so systemd-homed users
  count where `nsswitch.conf` lists `systemd` for `shadow`; an empty, `!` or
  `*` field means no password, and an account without a shadow entry keeps
  the lock. Without a password `system_server` sets no credential, removes one
  Droidloom set at an earlier start (it verifies Droidloom's credential
  first, so one it did not set stays and the cell stays `locked`), and sets
  `sys.droidloom.credential` to `none` once user 0 is unlocked. A password
  set later brings the credential back at the next start.
- servicemanager runs as root. In the cell it lets only root register the
  fingerprint, gatekeeper and `ISharedSecret/droidloom` names, only KeyMint's
  user (or root) register KeyMint's, and no process take over a name a live
  service holds.
- The authentication service runs as root and keeps its key and records in
  `/data/vendor/droidloom-authentication/private` (root, 0700).

## Optional host KeyMint endpoint

When the host exposes `/run/keymint/worker.sock` (`root:root`, `0600`), the
supervisor creates a per-cell relay socket at `<runtime_dir>.keymint.sock`
owned by KeyMint's UID (`nobody`, 9999) with mode `0600` and bind-mounts it at
`/dev/socket/droidloom/keymint` before Android init starts. Each accepted
connection relays `u32` little-endian length-prefixed `kmr-wire` CBOR frames up
to `32768` bytes to `/run/keymint/worker.sock`. Idle connections wait between
requests while mid-frame reads and host replies time out after 15 seconds. No
`/dev/tee*` node enters the cell.

When `/dev/socket/droidloom/keymint` is present, Android's KeyMint HAL runs in
hybrid mode: `IRemotelyProvisionedComponent/default` and attested key creation
(`attestation_key` or `Tag::AttestationChallenge`) plus operations on host-TEE
key blobs route over the socket, while non-attested keys, `ISecureClock/default`
and `ISharedSecret/default` remain on the local TA so existing Android storage
and `droidloom-authentication-service` keep working unchanged. When the socket
is absent, all KeyMint HALs use the local TA.

## Private audio endpoint (DLAUD001)

The user `droidloom-audio.socket` unit owns `%t/droidloom/audio.sock` under a
mode-0700 runtime directory. The supervisor may bind only that socket inode at
`/dev/socket/droidloom/audio`. The broker runs as the host user, independently
of rendering; it authenticates audioserver's kernel-mapped UID (1041 in the
preview). A broker restart preserves the listener inode and replaces all stream
generations. Stopping Droidloom stops the broker and listener through `PartOf`.

Each connection negotiates PCM16 little-endian, 48 kHz, one or two channels,
and four fixed-size sample allocations. Control records are exactly 64 bytes,
carry `DLAUD001`, a strictly increasing nonzero request ID, a random generation
and five bounded fields. The host alone sends sample FDs; clients cannot register
memory or supply graph metadata. A single acquired credit governs slot, byte
offset and frame count until submit. Short capture reads retain the remainder.
Malformed or stale commands and backend failure close that generation.
The PipeWire callback performs no socket I/O, allocation or PCM copy.

Capture requires an explicit host-user grant in addition to Android app
permissions. Revocation by removing the grant and restarting the broker stops
new sampling and closes old connections. It cannot erase delivered samples.
Dedicated memfds have immutable sizes; capture gets read-only descriptors.
Neither ALSA devices nor the unrestricted PipeWire socket/session bus enters
Android. Missing endpoint or denied capture uses timed silence; failure of an
already live transport is reported to Android rather than fabricating progress.
Production mapped identity, route/capability notifications and per-app host
attribution remain unfinished. See [audio implementation](../audio-integration-proposal.md)
and [threat model v2](../threat-model-v2.md).

## Network

Each cell owns a network namespace and one veth peer. Host policy assigns its
address, forwarding, DNS broker, anti-spoofing, and NAT/firewall objects under
a stable cell tag. Android `netd` may operate only inside the cell namespace.
Teardown removes every tagged host object even if Android is unresponsive.

Android sees its peer as `wlan0`, a Wi-Fi link: Droidloom's wificond and
supplicant report one open access point, and the host answers DHCP on the link
with the cell's single lease. See [Wi-Fi](../architecture.md#wi-fi).

The executable preview starts authenticated `adbd` on the cell's private
`10.177.0.2:5555` endpoint. Its host input rule permits only established IPv4
TCP replies from that endpoint before dropping other cell-originated host
traffic; inbound forwarding to the cell remains blocked. No host LAN listener
or forwarding exception is created for ADB.

The lifecycle owner runs `/usr/bin/adb` with the configured host user's UID,
primary GID, that user's supplementary groups and passwd home directory. It
never retains inherited daemon/root groups or starts a root ADB server. It starts
that user's default local ADB server through a separate transient user service,
so the server never belongs to the Droidloom lifecycle daemon's cgroup. It reuses
an existing server without replacing it, derives the public key without reading
user-selected paths as root, and projects the public key read-only at
`/adb_keys`. The private key stays in the user's `~/.android/adbkey`.
Runtime-generated read-only product properties enforce `ro.adb.secure=1` and
the `droidloom` device identity. Boot parameters supply
`ro.serialno=droidloom`. The generated init policy starts the existing AOSP
adbd service independently of USB configuration and retains the previously
projected classpath and CPU policy. Persistent Android data is preserved.

The product-property projection also clears `traced.relay_producer_port`: the
cell uses Android’s local Perfetto producer and consumer Unix sockets, without
an incoming VM relay listener. This avoids a `traced` restart loop on hosts
without AF_VSOCK while preserving normal tracing and its enable setting.

It names Android after the host as well across all partition `build.prop`
overlays (including `vendor/vendor_dlkm/etc/build.prop`). `ro.product.model` is
the host's device-tree model, or `Droidloom` without one. From the device tree's
first compatible (`oneplus,iceland` for "OnePlus Pad 4"), the vendor prefix
becomes `ro.product.manufacturer` and `ro.product.brand` when it matches the
model's first word (else `Droidloom`), the board suffix becomes
`ro.product.device` / `ro.build.product` (else `droidloom`), and
`droidloom_<device>` (or `droidloom`) becomes `ro.product.name` and the product
component of partition fingerprints, `ro.build.flavor`, `ro.build.description`
and `ro.build.display.id`. `ro.droidloom.device_name` is the host's pretty
hostname from `/etc/machine-info`, else its hostname, and `system_server` writes
it to `Settings.Global.DEVICE_NAME` at every start.

A connection worker uses bounded requests to the standard ADB host protocol
to retry registration with the user's server, including after server restarts.
Host requests cannot implicitly fork a server into the lifecycle daemon's
cgroup or replace a server with a different client version.
Teardown joins the worker and disconnects
only this transport before removing its route and generated configuration.
Missing host ADB or an unusable user home disables automatic ADB without
preventing Android boot. TCP transport serials remain address-based; the
stable ADB selector is `device:droidloom`.

## Construction transaction

Construction is fail-closed and rolls back in reverse ownership order:
reserve identity/cgroup, create namespaces, populate UID/GID maps, assemble
mounts and devices, create Binder contexts, create network policy, apply
resource limits, start init, then publish the per-user lifecycle handle. A
handle is published only after every prerequisite succeeds.

Teardown first refuses new launches, terminates the pidfd-owned namespace,
waits with a bound, kills the remaining cgroup if necessary, removes network
policy/veth, unmounts the private tree, removes runtime paths, and finally
releases the cgroup. Repeating teardown must be safe.

## Lifecycle readiness and progress

`running` means the namespace owner is alive. Android readiness additionally
requires `sys.boot_completed=1`, `sys.droidloom.framework_ready=1`, the native
framework RPC endpoint, the task-control socket and, for up to 20 seconds, the
unlocked Android user (`sys.droidloom.credential=verified`). Public `droidloomctl start`
and `restart` wait for readiness; `--no-wait` and internal `--cell` orchestration
retain service/cell-only startup. `droidloomctl wait` observes readiness without
starting or restarting the cell. `status` reports the current observed stage.
The framework sets its readiness property only after native listener setup and
authenticated descriptor delegation are available; policy initialization and
zygote restart/stop clear it.

Legacy lifecycle requests remain bare JSON objects with a single JSON response.
Interactive clients opt into progress with `{"request": <control request>}`.
The daemon sends newline-delimited `{"progress": "..."}` frames followed by the
normal response object. APK file descriptors still accompany the first request
byte and are accepted only for installation. UID authorization is unchanged;
boot observations are emitted only after authorizing the cell owner.

`stats` answers from files only, without entering the cell: whether the
framework and task-control sockets exist, time since start, the cell control
group's memory without its file cache (`memory.current` less `file`, plus
`shmem`), its swap, its `cpu.stat` usage, its processes and threads
(droidloomd left out) and those under Android's `apps` group, the time from
the cell's start until both sockets existed, Android's release version from
`system/build.prop`, and the model and device name from `product/etc/build.prop`.
A stopped cell answers with why it last ended, when it did not end on request.
Settings asks for it every few seconds.
`display` answers the built-in display's density (`dpi`) and the one it started
with (`initial_dpi`) from the framework RPC endpoint; `set_dpi` changes it.
`application_details` and `application_action` go to the framework RPC
endpoint: a package's version, install dates and storage, the store that
installed it (`installer`, the installing package Android records, null for
the system image, adb and the package installer), and stop, uninstall
(not for system packages), clear cache, clear data, or opening Android's App
info for it in a window.
Two actions stay on the host: `keep_running` and `stop_when_hidden` add a
package to, or take it off, `/var/lib/droidloom/users/UID/keep-running-v1.json`
(root's, readable by everyone; `{"packages": [...]}`), and
`application_details` answers it as `keep_running`. The presenter follows the
file: a window the compositor suspends (xdg `suspended`) stops its task,
except a listed app's away from Denial, as on Hyprland's hidden workspaces.
On Denial a window is suspended only when minimized or under the lock
screen, and the task stops all the same.

`nfc` and `set_nfc` (`enabled`) read and turn Android's own NFC switch, which
Android keeps across restarts. Both answer in `nfc`: `{"state": ...}` with
`absent` (neither `/dev/st21nfc` nor `/etc/droidloom/nfc` on the host),
`android_off` (no cell, or still starting), `off`, `on`, or `error` with a
`reason`: `no_controller` (set up, but the driver offers none), `not_set_up`,
`restart_android` (Android started without the controller) or `no_answer` from
Android's NFC service. `nfc` succeeds in every state and never waits for Android
to start; `set_nfc` fails in any state but `off` and `on`. Android switches in
the background, so `set_nfc` often answers the old state and the client asks
again.

`nfc_vibration` and `set_nfc_vibration` (`enabled`) read and set whether the
phone vibrates when a card comes to it, which it does until this is set. Both
answer in `nfc_vibration` and need neither Android nor NFC. droidloomd keeps it
in `/var/lib/droidloom/users/UID/nfc-vibration-v1.json` (root's, readable by
everyone; `{"enabled": false}`); the device broker reads the file at each card.

`set_do_not_disturb` (`enabled`) silences Android but for alarms and media, as
`cmd notification set_dnd alarms` does, or takes that back; `do_not_disturb`
reads whether Android is that quiet. Both answer in `do_not_disturb` and fail
while Android is not ready, without waiting for it. Taking it back ends only
"alarms only", the level this request sets, and only when this request set it,
which Android's global setting `droidloom_do_not_disturb` says: a mode the
person turned on in Android itself goes on. Setting it replaces Android's own "Do not disturb" when
that was turned on by hand, which does not come back after.
`droidloom-applications` sends the request: it
subscribes to Denial's settings document (`settings.document.subscribe` on
`DENIAL_SOCKET`, else `$XDG_RUNTIME_DIR/denial/control.sock`) and passes on
`notifications.doNotDisturb`, at the start, when it changes and when Android
started again, never the other way. Without Denial nothing is sent.

`show_password` and `set_show_password` (`enabled`) read and set whether Android
briefly shows characters typed into password fields, and answer in
`show_password`. Android 17 has one setting for touch and one for real keys next
to the older one: a set changes all three, and the answer is true as soon as one
is on. Both fail while Android is not ready, without waiting for it.

`open_permissions` opens Android's own overview of its permissions, each with
the apps that have it, in a new window that Android closes once it is hidden.
It answers before the window is there, and fails while Android is not ready,
without waiting for it or starting it.

Boot waiting is bounded at 120 seconds, with short timeouts on readiness probes.
Native framework replies have a 120-second deadline. Package-manager commands
use 110 seconds. Timed-out subprocess groups receive
a forced kill after a short grace period. Clients enforce a 250-second wall-clock
request deadline, including queue time, even if progress or partial bytes keep
arriving. Socket writes are bounded, and a full accept queue fails promptly.
Client disconnection does not tear down Android. A timed-out client's operation
may still complete, so its error advises checking the result before retrying.

The lifecycle daemon connects directly through the owned Android init's root
to private system-owned framework sockets and authenticates UID 1000. The
framework accepts root peers only. RPC uses a 12-byte DLFC/ABI/opcode/length
header, with 16 KiB requests and 8 MiB replies. Catalog event descriptors carry
big-endian u64 generations; connection always emits an initial generation.
Only the authorized cell owner receives a descriptor. Healthy subscriptions
block on events; reconnects resnapshot. Framework ABI 1 binds services,
InputFlinger, the daemon and catalog. Notification ABI 3 binds SystemUI and
presenter and requires a snapshot before accepting versioned deltas. Media ABI 1
binds SystemUI and presenter over host channel 6, `%t/droidloom/media.sock`
bound at `/dev/socket/droidloom-framework-host/media`: big-endian u32-framed
JSON, whole player records up to 1 MiB with artwork only when metadata
changed, and removals by player ID. The presenter answers with commands by
player ID and drops every player when the connection ends. Web links for the
host's browser use host channel 7, `%t/droidloom/links.sock`: one connection from
SystemUI per link, UTF-8 until its end, `http` and `https` only. A network the
user joins from an NFC tag uses host channel 10, `%t/droidloom/wifi.sock`: one
connection from SystemUI per network, a JSON object with `name` and, unless it
is open, `password` until its end. The presenter joins it over NetworkManager
and says on the desktop what became of it; it never logs either. Push ABI 1
binds SystemUI and presenter over host channel 8, `%t/droidloom/push.sock`
bound at `/dev/socket/droidloom-framework-host/push`: big-endian u32-framed
JSON up to 64 KiB. SystemUI is the Android UnifiedPush distributor (its
receiver and the `unifiedpush://link` activity) and sends `register` and
`unregister` by token; the presenter owns `org.droidloom.UnifiedPush` on the
session bus as a UnifiedPush `Connector2`, registers with the session's
`org.unifiedpush.Distributor.*` (Phonewave's first) and answers with
`new_endpoint`, `register_failed`, `message` (hex payload) and
`unregistered`. A token belongs to the package that registered it.
