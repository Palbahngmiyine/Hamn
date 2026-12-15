#!/bin/bash
# Build the immutable Ubuntu 24.04 arm64 VM image used by signed Hamn releases.
# This runs on a trusted Linux arm64 image-builder with libguestfs installed;
# it is deliberately not part of the hosted macOS candidate build.
set -euo pipefail
export LC_ALL=C

fail() {
    echo "hamn guest image: $*" >&2
    exit 1
}

sha256_file() {
    sha256sum "$1" | awk '{print $1}'
}

safe_regular() {
    [ -f "$1" ] && [ ! -L "$1" ]
}

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)
BASE_IMAGE=${HAMN_GUEST_BASE_IMAGE:-}
BASE_SHA256=${HAMN_GUEST_BASE_SHA256:-}
OUTPUT=${HAMN_GUEST_OUTPUT:-}
BASELINE_OUTPUT=${HAMN_GUEST_BASELINE_OUTPUT:-}
VIRT_CUSTOMIZE=${HAMN_VIRT_CUSTOMIZE:-virt-customize}
QEMU_IMG=${HAMN_QEMU_IMG:-qemu-img}
VIRT_RESIZE=${HAMN_VIRT_RESIZE:-virt-resize}
GUESTFISH=${HAMN_GUESTFISH:-guestfish}
TARGET_SIZE=8G
REVIEW_ONLY=${HAMN_GUEST_SIZE_REVIEW_ONLY:-0}
[[ "$REVIEW_ONLY" = 0 || "$REVIEW_ONLY" = 1 ]] || fail "invalid size review mode"
MAX_RELEASE_ASSET_SIZE=2147483648

[ -n "$BASE_IMAGE" ] && [ -n "$BASE_SHA256" ] && [ -n "$OUTPUT" ] ||
    fail "HAMN_GUEST_BASE_IMAGE, HAMN_GUEST_BASE_SHA256, and HAMN_GUEST_OUTPUT are required"
[[ "$BASE_SHA256" =~ ^[0-9a-f]{64}$ ]] ||
    fail "HAMN_GUEST_BASE_SHA256 must be lowercase SHA-256"
safe_regular "$BASE_IMAGE" || fail "base image is unsafe"
[ "$(sha256_file "$BASE_IMAGE")" = "$BASE_SHA256" ] ||
    fail "base image SHA-256 mismatch"
command -v "$VIRT_CUSTOMIZE" >/dev/null 2>&1 ||
    fail "virt-customize (libguestfs) is required on the trusted image builder"
command -v "$QEMU_IMG" >/dev/null 2>&1 ||
    fail "qemu-img is required on the trusted image builder"
command -v "$VIRT_RESIZE" >/dev/null 2>&1 ||
    fail "virt-resize (libguestfs) is required on the trusted image builder"
command -v "$GUESTFISH" >/dev/null 2>&1 ||
    fail "guestfish (libguestfs) is required on the trusted image builder"

OUTPUT_DIR=$(dirname "$OUTPUT")
[ -d "$OUTPUT_DIR" ] && [ ! -L "$OUTPUT_DIR" ] ||
    fail "guest image output directory is unsafe"
for artifact in "$OUTPUT" "$OUTPUT.sha256" "$OUTPUT.packages-before.tsv" \
    "$OUTPUT.packages-after.tsv" "$OUTPUT.size-report.json" "$OUTPUT.size-report.budget-proposal.json"; do
    [ ! -e "$artifact" ] && [ ! -L "$artifact" ] ||
        fail "guest image output already exists: $artifact"
done
WORK=$(mktemp -d "${TMPDIR:-/tmp}/hamn-guest-image.XXXXXX") ||
    fail "cannot create image build workspace"
STAGE_DIR=
STAGE=
COMPACT=
cleanup() {
    rm -rf "$WORK"
    if [ -n "$STAGE_DIR" ]; then
        rm -f "$STAGE" "$COMPACT"
        rmdir "$STAGE_DIR"
    fi
}
trap cleanup EXIT

# Evidence and size gates are C programs built here with the builder's own
# compiler into the private workspace; the builder needs no interpreter or Rust.
IMAGE_TOOL=$WORK/hamn-image-tool
make -s --no-print-directory -C "$ROOT/guest" IMAGE_TOOL="$IMAGE_TOOL" image-tool ||
    fail "cannot build the guest image tools"
if [ -n "$BASELINE_OUTPUT" ]; then
    "$IMAGE_TOOL" evidence check "$BASELINE_OUTPUT" \
        "$OUTPUT" "$OUTPUT.sha256" "$OUTPUT.packages-before.tsv" \
        "$OUTPUT.packages-after.tsv" "$OUTPUT.size-report.json" \
        "$OUTPUT.size-report.budget-proposal.json"
fi

STAGE_DIR=$(mktemp -d "$OUTPUT_DIR/.hamn-guest-image.XXXXXX") ||
    fail "cannot create private image stage"
STAGE=$STAGE_DIR/image.img
COMPACT=$STAGE_DIR/compressed.img

GUEST_MANIFEST=$WORK/guest-image.json
printf '%s\n' \
    '{"schemaVersion":1,"distribution":"ubuntu-24.04","architecture":"arm64",' \
    '"components":["docker","buildkit","containerd","runc","cni","dnsmasq","hamnd"]}' \
    >"$GUEST_MANIFEST"
SOURCE_ARCHIVE=$WORK/hamn-guest-sources.tar.gz
git -C "$ROOT" rev-parse --is-inside-work-tree | grep -qx true ||
    fail "guest image builder must run from a Git checkout"
COMMIT_EPOCH=$(git -C "$ROOT" show -s --format=%ct HEAD) ||
    fail "cannot resolve guest image source timestamp"
[[ "$COMMIT_EPOCH" =~ ^[1-9][0-9]*$ ]] ||
    fail "guest image source timestamp is invalid"
git -C "$ROOT" archive --format=tar HEAD -- guest vendor |
    gzip -n >"$SOURCE_ARCHIVE" ||
    fail "cannot archive tracked guest image sources"

# The Docker Engine package is Ubuntu's Moby-derived docker.io package. Its
# default Buildx driver uses BuildKit server components embedded in dockerd.
# Buildx remains a host Docker CLI plugin; its docker-container driver runs a
# dedicated BuildKit container in this guest through the Docker API.
BUILD_PACKAGES='gcc,make'
PACKAGES='curl,docker.io,containerd,runc,containernetworking-plugins,dnsmasq-base,nftables'
PROVISION=$WORK/provision.sh
cat >"$PROVISION" <<'EOF'
#!/bin/bash
set -euo pipefail
install -d -m 0755 /etc/hamn /opt/hamn
install -m 0644 /tmp/hamn-guest-image.json /etc/hamn/guest-image.json
tar -xzf /tmp/hamn-guest-sources.tar.gz -C /opt/hamn
getent group hamn >/dev/null || groupadd --system hamn
make -C /opt/hamn/guest install
systemctl enable hamnd.service
rm -rf /opt/hamn/guest /opt/hamn/vendor \
    /tmp/hamn-guest-sources.tar.gz
EOF
chmod 0755 "$PROVISION"
# Ubuntu's cloud image mounts the root ext4 with online discard. After an ext4
# error aborted the journal, a directory deleted just before came back from
# journal replay with zero-filled file data, and intact without discard (one
# isolated VM trial each, 2026-10-15): blocks freed in a transaction that never
# reached the log were still discarded. Any file replaced or deleted in that
# window is exposed. fstrim.timer trims free space weekly instead, so the
# sparse disk image can still release what the guest no longer uses.
# Only the base image's own root entry is rewritten; any other fstab is a new
# input to review. The file is rewritten in place, keeping its owner and mode.
ROOT_FSTAB=$WORK/root-fstab.sh
cat >"$ROOT_FSTAB" <<'EOF'
#!/bin/bash
set -euo pipefail
fstab=$1
if ! rewritten=$(awk -v OFS='\t' '
    /^[[:space:]]*(#|$)/ { print; next }
    $2 == "/" {
        roots++
        if ($3 != "ext4" || $4 != "discard,commit=30,errors=remount-ro")
            unexpected = 1
        $4 = "commit=30,errors=remount-ro"
    }
    ("," $4 ",") ~ /,discard(=[^,]*)?,/ { unexpected = 1 }
    { print }
    END { exit unexpected || roots != 1 }
' "$fstab"); then
    echo "hamn guest image: unexpected base image fstab: $fstab" >&2
    exit 1
fi
printf '%s\n' "$rewritten" >"$fstab"
EOF
chmod 0755 "$ROOT_FSTAB"

"$QEMU_IMG" create -q -f qcow2 "$STAGE" "$TARGET_SIZE"
"$VIRT_RESIZE" --format qcow2 --output-format qcow2 \
    --no-expand-content --expand /dev/sda1 "$BASE_IMAGE" "$STAGE"
if ! ROOT_LABEL=$("$GUESTFISH" --ro --format=qcow2 -a "$STAGE" <<'GUESTFISH_LABEL_COMMANDS'
run
vfs-label /dev/sda3
GUESTFISH_LABEL_COMMANDS
); then
    fail "cannot verify the resized guest root filesystem"
fi
[ "$ROOT_LABEL" = cloudimg-rootfs ] ||
    fail "resized guest root filesystem label is invalid"
if ! "$GUESTFISH" --rw --format=qcow2 -a "$STAGE" <<'GUESTFISH_RESIZE_COMMANDS'
run
e2fsck-f /dev/sda3
debug sh "resize2fs -f /dev/sda3"
GUESTFISH_RESIZE_COMMANDS
then
    fail "cannot check and force-expand the resized guest root filesystem"
fi
# The TCG appliance boots with its clock at 1970-01-01, and apt rejects any
# InRelease whose Date is later than that clock as "not valid yet". Ubuntu
# republishes -updates, -security and -backports several times a day, so only
# the build host's current time is at least every Date apt can fetch; the
# source commit's time is not once Ubuntu has published after it (release run
# 49471184055). It is read here, just before apt runs, so that a freshly
# published InRelease is as rarely as possible newer than the clock. A host
# clock earlier than the source commit is unsynchronized (or the commit's
# committer date is in the future), so it fails here, before apt runs, with
# both times rather than as an apt error.
BUILD_EPOCH=$(date -u +%s) ||
    fail "cannot read the build host clock"
[[ "$BUILD_EPOCH" =~ ^[1-9][0-9]*$ ]] ||
    fail "build host clock is invalid"
[ "$BUILD_EPOCH" -ge "$COMMIT_EPOCH" ] ||
    fail "build host clock $BUILD_EPOCH is earlier than the guest image source commit time $COMMIT_EPOCH; check the host clock and the commit's committer date"
# The dpkg path filters must be in place before the first package unpacks.
"$VIRT_CUSTOMIZE" -a "$STAGE" \
    --run-command "date -u -s '@$BUILD_EPOCH'" \
    --run-command 'timeout 30 getent ahostsv4 ports.ubuntu.com' \
    --upload "$ROOT/guest/image/dpkg-excludes:/etc/dpkg/dpkg.cfg.d/hamn-excludes" \
    --chmod '0644:/etc/dpkg/dpkg.cfg.d/hamn-excludes' \
    --install "$BUILD_PACKAGES,$PACKAGES" \
    --upload "$GUEST_MANIFEST:/tmp/hamn-guest-image.json" \
    --upload "$SOURCE_ARCHIVE:/tmp/hamn-guest-sources.tar.gz" \
    --upload "$PROVISION:/tmp/hamn-image-provision.sh" \
    --run-command 'bash /tmp/hamn-image-provision.sh' \
    --run-command 'rm -f /tmp/hamn-image-provision.sh' \
    --upload "$ROOT/guest/image/grub-hamn.cfg:/etc/default/grub.d/90-hamn.cfg" \
    --chmod '0644:/etc/default/grub.d/90-hamn.cfg' \
    --run-command 'update-grub' \
    --run-command "grep -q 'console=hvc0 fsck.repair=yes oops=panic panic=0' /boot/grub/grub.cfg" \
    --upload "$ROOT_FSTAB:/tmp/hamn-root-fstab.sh" \
    --run-command 'bash /tmp/hamn-root-fstab.sh /etc/fstab' \
    --run-command 'rm -f /tmp/hamn-root-fstab.sh' \
    --run-command 'systemctl enable fstrim.timer'

# Capture a compressed baseline before cleanup from this exact provisioned
# filesystem; separate builds could resolve different apt package versions.
BASELINE=$WORK/baseline.img
"$QEMU_IMG" convert -q -f qcow2 -O qcow2 \
    -o compression_type=zlib -c "$STAGE" "$BASELINE"
if [ -n "$BASELINE_OUTPUT" ]; then
    "$QEMU_IMG" compare -q -f qcow2 -F qcow2 "$STAGE" "$BASELINE" ||
        fail "baseline export changed provisioned guest-visible bytes"
fi
"$GUESTFISH" --ro --format=qcow2 -a "$STAGE" -i \
    command 'dpkg-query -W -f=${Package}\t${Version}\t${Installed-Size}\n' \
    >"$OUTPUT.packages-before.tsv"
"$VIRT_CUSTOMIZE" -a "$STAGE" \
    --upload "$ROOT/guest/image/slim-guest.sh:/root/hamn-image-slim.sh" \
    --run-command 'bash /root/hamn-image-slim.sh && rm /root/hamn-image-slim.sh'
"$GUESTFISH" --ro --format=qcow2 -a "$STAGE" -i \
    command 'dpkg-query -W -f=${Package}\t${Version}\t${Installed-Size}\n' \
    >"$OUTPUT.packages-after.tsv"
# fstrim is an offline libguestfs filesystem operation; unavailable discard is
# a build failure, not an excuse to claim a sparse image without evidence.
# Recreating the journal first leaves only zeroed journal blocks, instead of
# the provisioning writes that fstrim cannot discard from an allocated journal.
"$GUESTFISH" --rw add-drive "$STAGE" format:qcow2 discard:enable \
    : run \
    : debug sh "tune2fs -O ^has_journal /dev/sda3 && tune2fs -j /dev/sda3" \
    : e2fsck-f /dev/sda3 \
    : mount /dev/sda3 / : fstrim / : umount-all : shutdown

"$QEMU_IMG" convert -q -f qcow2 -O qcow2 \
    -o compression_type=zlib -c "$STAGE" "$COMPACT"
"$QEMU_IMG" compare -q -f qcow2 -F qcow2 "$STAGE" "$COMPACT" ||
    fail "compressed guest image changed guest-visible bytes"
OUTPUT_SIZE=$(wc -c <"$COMPACT" | tr -d '[:space:]')
[[ "$OUTPUT_SIZE" =~ ^[0-9]+$ ]] &&
    [ "$OUTPUT_SIZE" -lt "$MAX_RELEASE_ASSET_SIZE" ] ||
    fail "compressed guest image exceeds the GitHub release asset limit"
# Validate the decoder shipped to hosts independently against qemu-img.
cc -D_GNU_SOURCE -std=c11 -O2 -Wall -Wextra -Werror=implicit-function-declaration \
    -I"$ROOT/host" "$ROOT/guest/image/extract-check.c" \
    "$ROOT/host/image/qcow2.c" -lz -o "$WORK/extract-check"
"$WORK/extract-check" "$COMPACT" "$WORK/extracted.raw"
"$QEMU_IMG" convert -q -f qcow2 -O raw "$COMPACT" "$WORK/reference.raw"
[ "$(sha256_file "$WORK/extracted.raw")" = "$(sha256_file "$WORK/reference.raw")" ] || \
    fail "custom extractor differs from qemu-img reference bytes"
"$IMAGE_TOOL" verify-raw "$WORK/extracted.raw"
SIZE_OPTIONS=()
[ "$REVIEW_ONLY" = 0 ] || SIZE_OPTIONS+=(--review-only)
"$IMAGE_TOOL" verify-size \
    --baseline "$BASELINE" --candidate "$COMPACT" \
    --packages-before "$OUTPUT.packages-before.tsv" --packages-after "$OUTPUT.packages-after.tsv" \
    --report "$OUTPUT.size-report.json" --budget "$ROOT/guest/image/release-size-budget.json" \
    --base-sha256 "$BASE_SHA256" --source-revision "$(git -C "$ROOT" rev-parse HEAD)" \
    "${SIZE_OPTIONS[@]}"
rm -f "$STAGE"
STAGE=
mv -f "$COMPACT" "$OUTPUT"
COMPACT=
printf '%s  %s\n' "$(sha256_file "$OUTPUT")" "$(basename "$OUTPUT")" \
    >"$OUTPUT.sha256"
chmod 0644 "$OUTPUT" "$OUTPUT.sha256"
if [ -n "$BASELINE_OUTPUT" ]; then
    # Preserve the actual pre-cleanup artifact only after every existing gate.
    "$IMAGE_TOOL" evidence publish \
        "$BASELINE" "$BASELINE_OUTPUT" "$OUTPUT.size-report.json"
fi
if [ "$REVIEW_ONLY" = 1 ]; then
    echo "built review-only guest image; review size and physical runtime evidence before distribution: $OUTPUT"
else
    echo "built preconfigured Hamn Ubuntu 24.04 arm64 guest image: $OUTPUT"
fi
