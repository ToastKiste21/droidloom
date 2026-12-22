# shellcheck shell=bash disable=SC2034
# Shared settings; sourced by the numbered scripts.
set -euo pipefail
TAG=2026121600
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="${GRAPHENE_WORK:-$REPO/.work/graphene}"
SRC="$WORK/source" BUILD="$WORK/build" SYSROOT="$WORK/sysroot" ASIDE="$WORK/aside"
IMAGE=droidloom-graphene-builder
JOBS="${JOBS:-$(( $(nproc) > 4 ? $(nproc) - 4 : 1 ))}"
die() { echo "error: $*" >&2; exit 1; }
arch_vars() {
  case "${1:-}" in
    x86_64)  PRODUCT=droidloom_x86_64 BASE_PRODUCT=aosp_cf_x86_64_only_phone DEVICE=vsoc_x86_64_only LOCK=source-lock-x86_64.json CPU_ABI=x86_64;;
    aarch64) PRODUCT=droidloom_arm64 BASE_PRODUCT=aosp_cf_arm64_only_phone DEVICE=vsoc_arm64_only LOCK=source-lock.json CPU_ABI=arm64-v8a;;
    *) die "usage: $(basename "$0") x86_64|aarch64";;
  esac
  ARCH=$1; BASE="$BUILD/base-$ARCH-$TAG/images"
}
need_space() { local free; mkdir -p "$WORK"; free=$(df --output=avail -BG "$WORK" | tail -1 | tr -dc 0-9); [ "$free" -ge "$1" ] || die "$free GB free in $WORK, $1 GB needed"; }
# Droidloom's builder keeps its translator, Teto, where the tree has AOSP's own;
# the base image needs AOSP's. Only one of them is in the tree at a time.
tree_for() {
  local path="$SRC/frameworks/libs/binary_translation"; mkdir -p "$ASIDE"
  if [ "$1" = base ]; then
    if [ -e "$ASIDE/aosp-translator" ]; then rm -rf "$ASIDE/teto"; [ ! -e "$path" ] || mv "$path" "$ASIDE/teto"; mv "$ASIDE/aosp-translator" "$path"; fi
    if [ -e "$SRC/vendor/droidloom" ]; then rm -rf "$ASIDE/vendor-droidloom"; mv "$SRC/vendor/droidloom" "$ASIDE/vendor-droidloom"; fi
  else
    if [ ! -e "$ASIDE/aosp-translator" ]; then mv "$path" "$ASIDE/aosp-translator"; [ ! -e "$ASIDE/teto" ] || mv "$ASIDE/teto" "$path"; fi
    if [ -e "$ASIDE/vendor-droidloom" ]; then rm -rf "$SRC/vendor/droidloom"; mv "$ASIDE/vendor-droidloom" "$SRC/vendor/droidloom"; fi
  fi
}
