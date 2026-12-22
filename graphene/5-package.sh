#!/bin/bash
# Packs the result for pacman: 5-package.sh x86_64|aarch64
. "$(dirname "$0")/common.sh"
arch_vars "${1:-}"
[ -d "$BUILD/$ARCH/payload" ] || die "run 4-droidloom.sh $ARCH first"
out="$WORK/packages/$ARCH"; tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT; mkdir -p "$out"
cp "$REPO/graphene/PKGBUILD" "$tmp/"
sed "s/^CARCH=.*/CARCH=$ARCH/; s/^CHOST=.*/CHOST=$ARCH-unknown-linux-gnu/" /etc/makepkg.conf > "$tmp/makepkg.conf"
cd "$tmp"
PAYLOAD="$BUILD/$ARCH/payload" PKGDEST="$out" BUILDDIR="$tmp/build" PACKAGER="droidloom-graphene" \
  makepkg -f --nodeps --config "$tmp/makepkg.conf"
cd "$out"; sha256sum ./*.pkg.tar.zst > SHA256SUMS; ls -l "$out"
