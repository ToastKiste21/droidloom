# Droidloom on a GrapheneOS base

Droidloom runs Android apps in native Wayland windows. Upstream takes the Android
system partitions from Google's AOSP builds. This branch builds them from the
GrapheneOS source, tag `2026121600` (Android 17 QPR2, security patch 2026-12-05), and
ports Droidloom release 69 to it.

An unofficial experiment by one user. Not affiliated with or endorsed by the
GrapheneOS project or Droidloom: please report problems here, not to them.

## What you get, and what you do not

- **Sandboxed Google Play.** Install Google Play from the App Store app inside Android.
  It runs as an ordinary app without special privileges. `droidloom-gapps` is not
  used, and Play services get no location access by themselves.
- Vanadium as browser and WebView.
- **Not GrapheneOS's security.** Android runs in a container on your Linux kernel.
  Verified boot, GrapheneOS's kernel and its SELinux policy are not in effect.
- **A `userdebug` build signed with Android's public test keys.** An app signed with those
  keys can get system privileges inside Android. Install only apps you trust.
- Do not expect apps that need Play Integrity to work.
- No automatic updates: a new GrapheneOS release means porting and building again.

Left out compared to upstream: frame lanes (a speed-up; GrapheneOS's Android version
changed the code below it), five ANGLE patches (speed, Qualcomm features, logging) and
the `droidloom-gui` window.

## State

| | |
|---|---|
| x86_64 | Runs on one Arch Linux PC (KDE Plasma, AMD GPU, kernel 7.3). Working: windows, sound, input, network, Vanadium, Google sign-in, installing apps from Play. Not confirmed: push messages. |
| aarch64 | Builds. **Never started on a device yet.** |

These scripts are a cleaned-up version of the commands behind those builds. They have
not been run from start to finish on a fresh machine yet.

## Build

You need an x86_64 Linux PC with Docker, `repo`, `git`, `zip`, `hostname` (inetutils),
`erofs-utils`, Python 3.11 or newer, and `makepkg` for the last step. Plan for about
350 GB of disk. The base build peaks at about 25 GB of memory for x86_64 and 32 GB for
aarch64. On a 32-thread desktop, a base build takes one and a half to two hours.

```console
git clone -b graphene-17-qpr2 https://github.com/ToastKiste21/droidloom
cd droidloom
graphene/1-sync.sh               # GrapheneOS source, tag signature verified
graphene/2-base.sh x86_64        # system, system_ext and product images
graphene/4-droidloom.sh x86_64   # Droidloom's own parts, in a container
graphene/5-package.sh x86_64     # pacman packages
```

For ARM64, use `aarch64` and run `graphene/3-sysroot.sh` once before step 4.

- Everything goes to `.work/graphene`; set `GRAPHENE_WORK` to an absolute path to put it elsewhere.
- `JOBS` sets the parallel steps, `GOMEMLIMIT` the soft memory limit of the base
  build's analysis, `MEMORY` the hard limit of step 4.
- After step 2, `source/out` (over 120 GB) can be deleted.
- Your images are not byte-identical to mine. Step 2 therefore writes their hashes to
  `android/manifest/source-lock*.json`, which step 4 checks.

## Install

On Arch Linux (x86_64) or Arch Linux ARM:

```console
sudo pacman -U .work/graphene/packages/x86_64/*.pkg.tar.zst
droidloomctl start
```

- If Droidloom is already installed, back up its Android data first. Data made on
  upstream's base should not be carried over: point `data_dir` in
  `/etc/droidloom/cell.json` at a new directory, and keep the old one to go back.
- With upstream's package repository configured, the next system upgrade can replace
  these packages. Remove it, or add the three `droidloom-*` packages to `IgnorePkg`.
- The kernel needs what upstream's
  [installation guide](../docs/INSTALL.md) lists, binder in particular.
- The first start asks for administrator access, and from then on Droidloom starts with your session.
  `systemctl --user disable droidloom.service` turns that off.
- Upstream shares folders such as Downloads and Pictures with Android. To stop that,
  set `share_user_folders` to `false` in `/etc/droidloom/cell.json`.

## What changed in the code

- `android/graphene/`: patches for this Android version, some of them combining several
  of upstream's.
- `android/framework`, `android/surfaceflinger`, `android/inputflinger`, `android/aosp-patches`,
  `android/binder-compat`: upstream's patches, rebased.
- `tools/droidloom-update`: builds against a complete source checkout.
- `packaging/cell-spec-*.json`: GrapheneOS's app list.
- Linux 7.3: Connectivity's BPF programs for kernels from 7.3 on are used already, and
  netd's program does not switch itself off in the container's network namespace.

## Licenses

Droidloom is GPL-3.0-or-later; see [LICENSE](../LICENSE) and
[THIRD_PARTY.md](../THIRD_PARTY.md). GrapheneOS and Android components keep their own
licenses. GrapheneOS is a trademark of its owner and is named here only to say what the
base images are built from.
