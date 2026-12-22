#!/bin/bash
# Builds Droidloom's own parts against the base: 4-droidloom.sh x86_64|aarch64
. "$(dirname "$0")/common.sh"
arch_vars "${1:-}"; need_space 45
[ -f "$BASE/system.img" ] || die "run 2-base.sh $ARCH first"
options=(--product "$PRODUCT")
if [ "$ARCH" = aarch64 ]; then
  [ -d "$SYSROOT/usr/lib/pkgconfig" ] || die "run 3-sysroot.sh first"
  options+=(--sysroot /sysroot)
fi
docker build -t "$IMAGE" -f "$REPO/packaging/arch/Containerfile" "$REPO/packaging/arch"
tree_for droidloom
mkdir -p "$BUILD"/{aosp-source,android-out,home,cargo-home,driver} "$SRC/out-droidloom" "$SYSROOT"
# Without this file the builder would reset the projects of its own sparse checkout.
echo "Complete GrapheneOS checkout." > "$BUILD/package-source-ready"
# The builder sees fixed paths only, so no path of this machine gets into the programs.
exec docker run --rm --init --user "$(id -u):$(id -g)" --memory "${MEMORY:-32g}" --memory-swap "${MEMORY:-32g}" \
  -e HOME=/build/home -e CARGO_HOME=/build/cargo-home -e CARGO_TARGET_DIR=/build/driver \
  -e BUILD_USERNAME=droidloom -e BUILD_HOSTNAME=graphene -e BUILD_NUMBER="$TAG" -e USER=droidloom \
  -v "$REPO:/droidloom" -v "$BUILD:/build" -v "$SRC:/build/aosp-source" \
  -v "$BUILD/android-out:/build/aosp-source/out-droidloom" -v "$SYSROOT:/sysroot:ro" -w /droidloom "$IMAGE" \
  cargo run --locked --release -j "$JOBS" -p droidloom-update -- --source /droidloom \
  package-stage --work /build --destination "/build/$ARCH/payload" --jobs "$JOBS" "${options[@]}"
