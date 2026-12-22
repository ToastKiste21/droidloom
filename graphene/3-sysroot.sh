#!/bin/bash
# Only for aarch64: an Arch Linux ARM root the host programs link against, signatures verified.
. "$(dirname "$0")/common.sh"
docker build -t "$IMAGE" -f "$REPO/packaging/arch/Containerfile" "$REPO/packaging/arch"
mkdir -p "$SYSROOT"
docker run --rm --user 0 -v "$SYSROOT:/sysroot" -e OWNER="$(id -u):$(id -g)" "$IMAGE" bash -euc '
# Arch Linux ARM Build System
key=68B3537F39A313B3E574D06777193F152BDBE6A6
mkdir -p /keys /packages /sysroot/var/lib/pacman
pacman-key --gpgdir /keys --init >/dev/null 2>&1
curl -fsS "https://keyserver.ubuntu.com/pks/lookup?op=get&options=mr&search=0x$key" -o /key.asc
gpg --homedir /keys --import /key.asc
gpg --homedir /keys --with-colons --list-keys | grep -q "^fpr:*$key:"
pacman-key --gpgdir /keys --lsign-key $key >/dev/null
cat > /alarm.conf <<C
[options]
Architecture = aarch64
SigLevel = Required DatabaseOptional
RootDir = /sysroot
DBPath = /sysroot/var/lib/pacman
CacheDir = /packages
GPGDir = /keys
DisableSandbox
[core]
Server = http://mirror.archlinuxarm.org/aarch64/core
[extra]
Server = http://mirror.archlinuxarm.org/aarch64/extra
C
# "Exec format error" from the hooks is expected: nothing runs in this root.
pacman --config /alarm.conf -Sy --noconfirm --noscriptlet --needed glibc gcc-libs linux-api-headers \
  wayland wayland-protocols libxkbcommon libdrm mesa libpipewire pipewire systemd-libs dbus vulkan-icd-loader
chown -R "$OWNER" /sysroot; chmod -R u+rwX /sysroot'
