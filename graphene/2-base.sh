#!/bin/bash
# Builds the system, system_ext and product images: 2-base.sh x86_64|aarch64
. "$(dirname "$0")/common.sh"
arch_vars "${1:-}"; need_space 150
for tool in zip hostname fsck.erofs dump.erofs python3; do command -v $tool >/dev/null || die "missing: $tool"; done
[ -e "$SRC/build/envsetup.sh" ] || die "run 1-sync.sh first"
tree_for base
# Keeps Soong's analysis within GOMEMLIMIT.
grep -q 'limit := os.Getenv("GOMEMLIMIT")' "$SRC/build/soong/ui/build/soong.go" ||
  git -C "$SRC/build/soong" apply "$REPO/android/aosp-patches/0041-soong-analysis-memory-limit.patch"
( cd "$SRC"; set +eu
  export SOONG_NINJA=ninja GOMEMLIMIT="${GOMEMLIMIT:-27GiB}" BUILD_NUMBER=$TAG BUILD_USERNAME=droidloom BUILD_HOSTNAME=graphene
  source build/envsetup.sh && lunch "$BASE_PRODUCT-cur-userdebug" && m -j"$JOBS" systemimage systemextimage productimage ) || die "the base build failed"
out="$SRC/out/target/product/$DEVICE"
mkdir -p "$BASE"
for name in system system_ext product; do
  fsck.erofs "$out/$name.img" >/dev/null
  cp --reflink=auto "$out/$name.img" "$BASE/"
done
python3 "$REPO/graphene/lock.py" "$REPO/android/manifest/$LOCK" "$BASE" "$BASE_PRODUCT-userdebug" "$CPU_ABI"
echo "Base images: $BASE"
echo "The build's intermediates, $SRC/out, are no longer needed."
