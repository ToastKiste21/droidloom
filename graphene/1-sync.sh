#!/bin/bash
# Downloads the GrapheneOS source at the pinned tag and verifies the tag's signature.
. "$(dirname "$0")/common.sh"
need_space 180
mkdir -p "$SRC"; cd "$SRC"
repo init -u https://github.com/GrapheneOS/platform_manifest.git -b "refs/tags/$TAG" --depth=1 </dev/null
curl -fsS https://grapheneos.org/allowed_signers -o "$WORK/allowed_signers"
git -C .repo/manifests config gpg.ssh.allowedSignersFile "$WORK/allowed_signers"
git -C .repo/manifests verify-tag "$TAG" || die "the signature of tag $TAG does not verify"
repo sync -c --no-tags --no-clone-bundle -j"${SYNC_JOBS:-8}" --retry-fetches=3 </dev/null
