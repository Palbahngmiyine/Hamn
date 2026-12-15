#!/bin/bash
set -euo pipefail
# A failing assertion must name itself; CI otherwise shows only the exit.
trap 'echo "FAIL: ${BASH_SOURCE[0]}:$LINENO: $BASH_COMMAND" >&2' ERR

GUEST_ROOT=$(cd "$(dirname "$0")/.." && pwd)
PROJECT_ROOT=$(cd "$GUEST_ROOT/.." && pwd)
BUILDER=$GUEST_ROOT/image/build-ubuntu-24.04-arm64.sh
WORK=$(mktemp -d)
cleanup() {
    rm -rf "$WORK"
}
trap cleanup EXIT

bash -n "$BUILDER"
if "$BUILDER" >"$WORK/missing.out" 2>"$WORK/missing.err"; then
    echo "FAIL: guest image builder accepted missing required inputs" >&2
    exit 1
fi
grep -Fq 'HAMN_GUEST_BASE_IMAGE' "$WORK/missing.err"
grep -Fq 'docker.io,containerd,runc,containernetworking-plugins' "$BUILDER"
grep -Fq "PACKAGES='curl,docker.io,containerd,runc,containernetworking-plugins,dnsmasq-base,nftables'" "$BUILDER"
grep -Fq '"components":["docker","buildkit","containerd","runc","cni","dnsmasq","hamnd"]' "$BUILDER"
# The image runs arm64 only: the builder installs no amd64 emulation package,
# registers no binfmt handler and lists no binfmt component.
if grep -Eq 'qemu-user|qemu-x86_64|binfmt' "$BUILDER"; then
    echo "FAIL: guest image builder still provisions amd64 emulation" >&2
    exit 1
fi
if grep -Eiq 'k3s|HAMN_RELEASE_PUBLIC_KEY' "$BUILDER" "$GUEST_ROOT/Makefile"; then
    echo "FAIL: new guest image still includes managed K3s inputs" >&2
    exit 1
fi
grep -Fq 'make -C /opt/hamn/guest install' "$BUILDER"
grep -Fq 'groupadd --system hamn' "$BUILDER"
grep -Fq 'systemctl enable hamnd.service' "$BUILDER"
if grep -Eq 'shared|\.\./shared' "$BUILDER" "$GUEST_ROOT/Makefile"; then
    echo "FAIL: guest image source inputs retain the removed shared tree" >&2
    exit 1
fi
# Evidence and size gates run as the C tool built into the private workspace.
grep -Fq 'make -s --no-print-directory -C "$ROOT/guest" IMAGE_TOOL="$IMAGE_TOOL" image-tool' "$BUILDER"
for gate in 'evidence check' 'verify-raw' 'verify-size' 'evidence publish'; do
    grep -Fq "\"\$IMAGE_TOOL\" $gate" "$BUILDER"
done
# Neither the builder nor the image needs an interpreter: none is installed,
# pinned against autoremove, or required by the offline image check.
SLIM=$GUEST_ROOT/image/slim-guest.sh
if grep -Eiq 'python|\.py([^[:alnum:]_]|$)' "$BUILDER" "$SLIM"; then
    echo "FAIL: guest image build still installs or runs Python" >&2
    exit 1
fi
grep -Fq '/usr/local/libexec/hamn/guest-json' "$SLIM"
# Only the six CNI plugins Hamn links stay; the image checks the filters took
# effect after installation.
EXCLUDES=$GUEST_ROOT/image/dpkg-excludes
for rule in \
    'path-exclude=/usr/lib/cni/*' \
    'path-include=/usr/lib/cni/bridge' 'path-include=/usr/lib/cni/host-local' \
    'path-include=/usr/lib/cni/loopback' 'path-include=/usr/lib/cni/portmap' \
    'path-include=/usr/lib/cni/firewall' 'path-include=/usr/lib/cni/tuning'; do
    grep -Fxq -- "$rule" "$EXCLUDES"
done
if grep -Eq '^path-exclude=.*(docker|containerd$|/runc$|dnsmasq|hamn)' "$EXCLUDES"; then
    echo "FAIL: dpkg path filters exclude a required runtime component" >&2
    exit 1
fi
if grep -Eq 'qemu|binfmt' "$EXCLUDES"; then
    echo "FAIL: dpkg path filters still keep amd64 emulation files" >&2
    exit 1
fi
# The kernel command line keeps the cloud image's consoles, makes the
# virtio console that the host logs /dev/console, repairs the root
# filesystem at boot instead of stopping at "RUN fsck MANUALLY", panics on an
# oops and waits after a panic for the host to stop the VM.
GRUB_SETTINGS=$GUEST_ROOT/image/grub-hamn.cfg
COMMAND_LINE=$(GRUB_CMDLINE_LINUX_DEFAULT='console=tty1 console=ttyAMA0'
    . "$GRUB_SETTINGS"
    printf '%s' "$GRUB_CMDLINE_LINUX_DEFAULT")
[ "$COMMAND_LINE" = 'console=tty1 console=ttyAMA0 console=hvc0 fsck.repair=yes oops=panic panic=0' ]
grep -Fq 'for name in snapd lxd-installer ubuntu-cloud-minimal; do' "$SLIM"
grep -Fq 'for command in cloud-init sshd sudo netplan git; do' "$SLIM"
grep -Fq 'if installed dnsmasq; then' "$SLIM"
if grep -Eq 'qemu-x86_64-static|binfmt-support\.service' "$SLIM"; then
    echo "FAIL: offline image check still requires amd64 emulation" >&2
    exit 1
fi

# slim-guest.sh runs only on the Linux image builder. Its amd64 absence checks
# run here with their /usr paths moved into a fixture root and `installed`
# answered from a list of package names.
SLIM_ROOT=$WORK/slim-root
SLIM_PACKAGES=$WORK/slim-packages
SLIM_ABSENCE=$WORK/slim-amd64-absence.sh
mkdir -p "$SLIM_ROOT/usr/bin" "$SLIM_ROOT/usr/lib/binfmt.d"
: >"$SLIM_PACKAGES"
{
    echo 'set -euo pipefail'
    echo "installed() { grep -Fxq -- \"\$1\" '$SLIM_PACKAGES'; }"
    sed -n '/^for name in qemu-user-static binfmt-support; do$/,/^test /{/^test /!p;}' \
        "$SLIM" | sed "s|/usr/|$SLIM_ROOT/usr/|g"
} >"$SLIM_ABSENCE"
grep -Fq 'compgen -G' "$SLIM_ABSENCE"
bash "$SLIM_ABSENCE"
reject_slim() {
    local reason=$1
    if bash "$SLIM_ABSENCE" 2>"$WORK/slim-absence.err"; then
        echo "FAIL: slim-guest accepted amd64 emulation: $reason" >&2
        exit 1
    fi
    grep -Fq "slim-guest: $reason" "$WORK/slim-absence.err"
}
for package in qemu-user-static binfmt-support; do
    echo "$package" >"$SLIM_PACKAGES"
    reject_slim "the amd64 emulation package $package is installed"
done
: >"$SLIM_PACKAGES"
reject_leftover() {
    : >"$SLIM_ROOT/$1"
    reject_slim "amd64 emulation files remain: $SLIM_ROOT/$2"
    rm "$SLIM_ROOT/$1"
}
reject_leftover usr/bin/qemu-x86_64-static 'usr/bin/qemu-*'
reject_leftover usr/bin/qemu-x86_64 'usr/bin/qemu-*'
reject_leftover usr/lib/binfmt.d/qemu-x86_64.conf 'usr/lib/binfmt.d/qemu-*'
ln -s "$WORK/no-such-interpreter" "$SLIM_ROOT/usr/lib/binfmt.d/qemu-x86_64.conf"
reject_slim "amd64 emulation files remain: $SLIM_ROOT/usr/lib/binfmt.d/qemu-*"
rm "$SLIM_ROOT/usr/lib/binfmt.d/qemu-x86_64.conf"
bash "$SLIM_ABSENCE"

# Exercise the archive path in an isolated Git checkout. The injected
# untracked shared/ file must not become an immutable image input.
REPO=$WORK/repo
mkdir -p "$REPO"
# Through a file: a reading tar stops at the end-of-archive marker, and a
# writer still sending padding then dies of SIGPIPE (CI run 36148429857).
git -C "$PROJECT_ROOT" archive --format=tar -o "$WORK/sources.tar" HEAD -- \
    guest vendor host/image
tar -C "$REPO" -xf "$WORK/sources.tar"
cp "$GUEST_ROOT"/image/*.sh "$GUEST_ROOT"/image/*.c "$GUEST_ROOT"/image/*.h \
    "$GUEST_ROOT"/image/*.json "$GUEST_ROOT"/image/dpkg-excludes \
    "$GUEST_ROOT"/image/grub-hamn.cfg "$REPO/guest/image/"
mkdir -p "$REPO/guest/json"
cp "$GUEST_ROOT"/json/*.c "$GUEST_ROOT"/json/*.h "$REPO/guest/json/"
cp "$GUEST_ROOT/Makefile" "$REPO/guest/Makefile"
cp "$PROJECT_ROOT"/host/image/qcow2.{c,h} "$REPO/host/image/"
git -C "$REPO" init -q
git -C "$REPO" config user.name hamn-test
git -C "$REPO" config user.email hamn-test@example.invalid
git -C "$REPO" add guest vendor host
# Release run 49471184055: Ubuntu republished noble-updates after the release
# commit and before the build, and apt rejected it with the commit-time clock.
FIXTURE_COMMIT_EPOCH=1797297946 # 2026-12-15T01:25:46Z, the release commit
ARCHIVE_DATE_EPOCH=1797306281   # 2026-12-15T03:44:41Z, the republished InRelease
HOST_EPOCH=1797312644           # 2026-12-15T05:30:44Z, the build
GIT_AUTHOR_DATE="$FIXTURE_COMMIT_EPOCH +0000" \
GIT_COMMITTER_DATE="$FIXTURE_COMMIT_EPOCH +0000" \
    git -C "$REPO" commit -qm 'guest image source fixture'
mkdir "$REPO/shared"
printf 'must not be archived\n' >"$REPO/shared/untracked-input"

mkdir "$WORK/bin"
cat >"$WORK/bin/sha256sum" <<'EOF'
#!/bin/bash
exec shasum -a 256 "$@"
EOF
cat >"$WORK/bin/ssh-keygen" <<'EOF'
#!/bin/bash
case "$1" in
    -lf) echo '256 SHA256:test hamn (ED25519)' ;;
    -Y) [ "${2:-}" = verify ] ;;
    *) exit 1 ;;
esac
EOF
# The builder reads the host clock only as `date -u +%s`; each run chooses that
# time, or `fail` for a clock that cannot be read.
cat >"$WORK/bin/date" <<'EOF'
#!/bin/bash
set -euo pipefail
if [ "$#" -ne 2 ] || [ "$1" != -u ] || [ "$2" != +%s ]; then
    echo "unexpected host date call: $*" >&2
    exit 2
fi
[ "$HAMN_TEST_HOST_EPOCH" != fail ] || exit 1
printf '%s\n' "$HAMN_TEST_HOST_EPOCH"
EOF
cat >"$WORK/virt-customize" <<'EOF'
#!/bin/bash
set -euo pipefail
printf '%s\n' "$@" >>"$HAMN_TEST_VIRT_ARGUMENTS"
for argument in "$@"; do
    case "$argument" in
        *:/tmp/hamn-guest-sources.tar.gz)
            tar -tzf "${argument%:/tmp/hamn-guest-sources.tar.gz}" \
                >"$HAMN_TEST_ARCHIVE_LIST"
            ;;
        *:/tmp/hamn-root-fstab.sh)
            cp "${argument%:/tmp/hamn-root-fstab.sh}" \
                "$HAMN_TEST_ROOT_FSTAB_SCRIPT"
            ;;
    esac
done
# apt rejects an InRelease whose Date is later than the appliance clock as not
# valid yet. The appliance clock is 1970-01-01 until a command sets it.
clock=0
clock_pattern="^date -u -s '@([0-9]+)'\$"
previous=
for argument in "$@"; do
    if [ "$previous" = --run-command ] && [[ $argument =~ $clock_pattern ]]; then
        clock=${BASH_REMATCH[1]}
    fi
    if [ "$argument" = --install ] && [ "$clock" -lt "$HAMN_TEST_ARCHIVE_DATE" ]; then
        echo "E: Release file for http://ports.ubuntu.com/ubuntu-ports/dists/noble-updates/InRelease is not valid yet" >&2
        exit 100
    fi
    previous=$argument
done
exit 0
EOF
cat >"$WORK/qemu-img" <<'EOF'
#!/bin/bash
set -euo pipefail
printf '%s\n' "$@" >>"$HAMN_TEST_QEMU_ARGUMENTS"
case "$1" in
    create)
        [ "$2" = -q ] && [ "$3" = -f ] && [ "$4" = qcow2 ]
        : >"$5"
        ;;
    convert)
        [ "$2" = -q ] && [ "$3" = -f ] && [ "$4" = qcow2 ]
        [ "$5" = -O ] && [ "$6" = qcow2 ]
        [ "$7" = -o ] && [ "$8" = compression_type=zlib ] && [ "$9" = -c ]
        cp "${10}" "${11}"
        ;;
    compare)
        [ "$2" = -q ] && [ "$3" = -f ] && [ "$4" = qcow2 ]
        [ "$5" = -F ] && [ "$6" = qcow2 ]
        cmp "$7" "$8"
        ;;
    *) exit 1 ;;
esac
EOF
cat >"$WORK/virt-resize" <<'EOF'
#!/bin/bash
set -euo pipefail
printf '%s\n' "$@" >"$HAMN_TEST_RESIZE_ARGUMENTS"
[ -f "${@: -2:1}" ] && [ -f "${@: -1}" ]
EOF
cat >"$WORK/guestfish" <<'EOF'
#!/bin/bash
set -euo pipefail
case " $* " in
    *" command "*) printf 'docker.io\t28.0\t12345\n'; exit 0 ;;
    *" fstrim "*)
        [[ " $* " == *" discard:enable "* ]]
        printf '%s\n' "$@" >"$HAMN_TEST_GUESTFISH_TRIM_ARGUMENTS"
        exit 0
        ;;
esac
commands=$(cat)
case "$commands" in
    *"vfs-label /dev/sda3"*)
        printf '%s\n' "$@" >"$HAMN_TEST_GUESTFISH_LABEL_ARGUMENTS"
        printf '%s\n' "$commands" >"$HAMN_TEST_GUESTFISH_LABEL_COMMANDS"
        printf 'cloudimg-rootfs\n'
        ;;
    *"e2fsck-f /dev/sda3"*)
        printf '%s\n' "$@" >"$HAMN_TEST_GUESTFISH_RESIZE_ARGUMENTS"
        printf '%s\n' "$commands" >"$HAMN_TEST_GUESTFISH_RESIZE_COMMANDS"
        ;;
    *) exit 1 ;;
esac
EOF
chmod 0755 "$WORK/bin/sha256sum" "$WORK/bin/ssh-keygen" "$WORK/bin/date" \
    "$WORK/virt-customize" "$WORK/qemu-img" "$WORK/virt-resize" \
    "$WORK/guestfish"

BASE=$WORK/base.img
printf 'base image fixture\n' >"$BASE"
BASE_SHA256=$(shasum -a 256 "$BASE" | awk '{print $1}')
# Runs the builder with its outputs and the fake tools' records in RUN_DIR.
# The host clock reads HOST_CLOCK, and the archive's newest InRelease is dated
# ARCHIVE_DATE (both in seconds since the epoch).
run_builder() {
    local run_dir=$1 host_clock=$2 archive_date=$3
    PATH="$WORK/bin:$PATH" \
    HAMN_GUEST_BASE_IMAGE="$BASE" \
    HAMN_GUEST_BASE_SHA256="$BASE_SHA256" \
    HAMN_GUEST_OUTPUT="$run_dir/guest.img" \
    HAMN_GUEST_BASELINE_OUTPUT="$run_dir/baseline.img" \
    HAMN_VIRT_CUSTOMIZE="$WORK/virt-customize" \
    HAMN_QEMU_IMG="$WORK/qemu-img" \
    HAMN_VIRT_RESIZE="$WORK/virt-resize" \
    HAMN_GUESTFISH="$WORK/guestfish" \
    HAMN_TEST_HOST_EPOCH="$host_clock" \
    HAMN_TEST_ARCHIVE_DATE="$archive_date" \
    HAMN_TEST_ARCHIVE_LIST="$run_dir/archive.list" \
    HAMN_TEST_VIRT_ARGUMENTS="$run_dir/virt-arguments" \
    HAMN_TEST_QEMU_ARGUMENTS="$run_dir/qemu-arguments" \
    HAMN_TEST_RESIZE_ARGUMENTS="$run_dir/resize-arguments" \
    HAMN_TEST_GUESTFISH_LABEL_ARGUMENTS="$run_dir/guestfish-label-arguments" \
    HAMN_TEST_GUESTFISH_LABEL_COMMANDS="$run_dir/guestfish-label-commands" \
    HAMN_TEST_GUESTFISH_RESIZE_ARGUMENTS="$run_dir/guestfish-resize-arguments" \
    HAMN_TEST_GUESTFISH_RESIZE_COMMANDS="$run_dir/guestfish-resize-commands" \
    HAMN_TEST_GUESTFISH_TRIM_ARGUMENTS="$run_dir/guestfish-trim-arguments" \
    HAMN_TEST_ROOT_FSTAB_SCRIPT="$run_dir/root-fstab.sh" \
    "$REPO/guest/image/build-ubuntu-24.04-arm64.sh" \
        >"$run_dir/build.out" 2>"$run_dir/build.err"
}

OUTPUT=$WORK/guest.img
ARCHIVE_LIST=$WORK/archive.list
VIRT_ARGUMENTS=$WORK/virt-arguments
QEMU_ARGUMENTS=$WORK/qemu-arguments
RESIZE_ARGUMENTS=$WORK/resize-arguments
GUESTFISH_LABEL_ARGUMENTS=$WORK/guestfish-label-arguments
GUESTFISH_LABEL_COMMANDS=$WORK/guestfish-label-commands
GUESTFISH_RESIZE_ARGUMENTS=$WORK/guestfish-resize-arguments
GUESTFISH_RESIZE_COMMANDS=$WORK/guestfish-resize-commands
GUESTFISH_TRIM_ARGUMENTS=$WORK/guestfish-trim-arguments
ROOT_FSTAB_SCRIPT=$WORK/root-fstab.sh
if run_builder "$WORK" "$HOST_EPOCH" "$ARCHIVE_DATE_EPOCH"; then
    echo "FAIL: empty synthetic image passed actual extraction validation" >&2
    exit 1
fi
if grep -Fq 'is not valid yet' "$WORK/build.err"; then
    echo "FAIL: apt rejected an InRelease published after the source commit; the appliance clock must come from the build host" >&2
    cat "$WORK/build.err" >&2
    exit 1
fi
grep -Fq 'qcow2: file too small' "$WORK/build.err" || {
    echo "FAIL: the synthetic image was not rejected by qcow2 extraction" >&2
    cat "$WORK/build.err" >&2
    exit 1
}
[ ! -e "$OUTPUT" ]
[ ! -e "$WORK/baseline.img" ]
[ ! -e "$WORK/baseline.img.sha256" ]

grep -Fxq 8G "$QEMU_ARGUMENTS"
grep -Fxq convert "$QEMU_ARGUMENTS"
grep -Fxq compression_type=zlib "$QEMU_ARGUMENTS"
grep -Fxq -- -c "$QEMU_ARGUMENTS"
grep -Fxq compare "$QEMU_ARGUMENTS"
grep -Fq 'MAX_RELEASE_ASSET_SIZE=2147483648' "$BUILDER"
grep -Fxq -- --format "$RESIZE_ARGUMENTS"
grep -Fxq -- --output-format "$RESIZE_ARGUMENTS"
grep -Fxq -- --expand "$RESIZE_ARGUMENTS"
grep -Fxq -- --no-expand-content "$RESIZE_ARGUMENTS"
grep -Fxq /dev/sda1 "$RESIZE_ARGUMENTS"
grep -Fxq -- --ro "$GUESTFISH_LABEL_ARGUMENTS"
grep -Fxq -- --format=qcow2 "$GUESTFISH_LABEL_ARGUMENTS"
grep -Fxq 'vfs-label /dev/sda3' "$GUESTFISH_LABEL_COMMANDS"
grep -Fxq -- --rw "$GUESTFISH_RESIZE_ARGUMENTS"
grep -Fxq -- --format=qcow2 "$GUESTFISH_RESIZE_ARGUMENTS"
grep -Fxq 'e2fsck-f /dev/sda3' "$GUESTFISH_RESIZE_COMMANDS"
grep -Fxq 'debug sh "resize2fs -f /dev/sda3"' "$GUESTFISH_RESIZE_COMMANDS"
# The journal is recreated and checked before fstrim, in the builder and in
# generated variations alike.
JOURNAL_RESET='tune2fs -O ^has_journal /dev/sda3 && tune2fs -j /dev/sda3'
grep -Fq -- "#define JOURNAL_RESET \"$JOURNAL_RESET\"" "$GUEST_ROOT/image/variations.c"
awk -v reset="$JOURNAL_RESET" '
    $0 == reset && previous == "sh" { journal = NR }
    $0 == "e2fsck-f" { check = NR }
    $0 == "mount" { mount = NR }
    $0 == "fstrim" { trim = NR }
    { previous = $0 }
    END { exit !(journal > 0 && check > journal && mount > check && trim > mount) }
' "$GUESTFISH_TRIM_ARGUMENTS" || {
    echo "FAIL: the builder must recreate and check the journal before fstrim" >&2
    exit 1
}

[ "$(git -C "$REPO" show -s --format=%ct HEAD)" = "$FIXTURE_COMMIT_EPOCH" ]
if grep -Fxq "date -u -s '@$FIXTURE_COMMIT_EPOCH'" "$VIRT_ARGUMENTS"; then
    echo "FAIL: the appliance clock must come from the build host, not the source commit" >&2
    exit 1
fi
EXPECTED_CLOCK_COMMAND="date -u -s '@$HOST_EPOCH'"
awk -v expected="$EXPECTED_CLOCK_COMMAND" '
    $0 == "--run-command" {
        getline
        if ($0 == expected && clock == 0) clock = NR
        if ($0 == "timeout 30 getent ahostsv4 ports.ubuntu.com") dns = NR
        next
    }
    $0 == "--upload" {
        getline
        if ($0 ~ /\/guest\/image\/dpkg-excludes:\/etc\/dpkg\/dpkg.cfg.d\/hamn-excludes$/) excludes = NR
        next
    }
    $0 == "--install" { install = NR }
    END { exit !(clock > 0 && dns > clock && excludes > dns && install > excludes) }
' "$VIRT_ARGUMENTS" || {
    echo "FAIL: guest image builder must set its clock, check DNS and install its dpkg path filters before package installation" >&2
    exit 1
}

# A host clock that cannot be read, is not a positive decimal, or is earlier
# than the source commit stops the build before virt-customize runs apt. The
# clock is read after the resize, so virt-resize and guestfish have already run.
reject_host_clock() {
    local case_name=$1 host_clock=$2 message=$3
    local run_dir=$WORK/host-clock-$case_name
    mkdir "$run_dir"
    if run_builder "$run_dir" "$host_clock" 0; then
        echo "FAIL: guest image builder accepted host clock case $case_name" >&2
        exit 1
    fi
    grep -Fq "$message" "$run_dir/build.err" || {
        echo "FAIL: host clock case $case_name was not rejected with: $message" >&2
        cat "$run_dir/build.err" >&2
        exit 1
    }
    [ ! -e "$run_dir/virt-arguments" ] || {
        echo "FAIL: virt-customize ran in host clock case $case_name" >&2
        exit 1
    }
    if compgen -G "$run_dir/.hamn-guest-image.*" >/dev/null; then
        echo "FAIL: host clock case $case_name left the image stage behind" >&2
        exit 1
    fi
}
reject_host_clock unreadable fail 'cannot read the build host clock'
reject_host_clock empty '' 'build host clock is invalid'
reject_host_clock zero 0 'build host clock is invalid'
reject_host_clock fractional "$HOST_EPOCH.5" 'build host clock is invalid'
# The message names both times, since a future committer date fails the same way.
reject_host_clock pre-commit "$((FIXTURE_COMMIT_EPOCH - 1))" \
    "build host clock $((FIXTURE_COMMIT_EPOCH - 1)) is earlier than the guest image source commit time $FIXTURE_COMMIT_EPOCH"

# A host clock equal to the source commit is accepted and used as is.
RUN_DIR=$WORK/host-clock-at-commit
mkdir "$RUN_DIR"
if run_builder "$RUN_DIR" "$FIXTURE_COMMIT_EPOCH" "$FIXTURE_COMMIT_EPOCH"; then
    echo "FAIL: empty synthetic image passed actual extraction validation" >&2
    exit 1
fi
grep -Fq 'qcow2: file too small' "$RUN_DIR/build.err" &&
    grep -Fxq "date -u -s '@$FIXTURE_COMMIT_EPOCH'" "$RUN_DIR/virt-arguments" || {
    echo "FAIL: a host clock equal to the source commit was not used" >&2
    cat "$RUN_DIR/build.err" >&2
    exit 1
}

# The fake archive's check is live: an InRelease published after the host
# clock is still rejected, as apt does when Ubuntu publishes between the clock
# read and apt's fetch.
RUN_DIR=$WORK/host-clock-before-archive
mkdir "$RUN_DIR"
if run_builder "$RUN_DIR" "$((ARCHIVE_DATE_EPOCH - 1))" "$ARCHIVE_DATE_EPOCH"; then
    echo "FAIL: an InRelease newer than the appliance clock was accepted" >&2
    exit 1
fi
grep -Fq 'is not valid yet' "$RUN_DIR/build.err" || {
    echo "FAIL: an InRelease newer than the appliance clock was not rejected by apt" >&2
    cat "$RUN_DIR/build.err" >&2
    exit 1
}

# The command line is installed into the provisioned image, before the
# baseline that size variations start from, and the build fails unless
# update-grub put it into grub.cfg.
awk '
    $0 == "--run-command" {
        getline
        if ($0 == "bash /tmp/hamn-image-provision.sh") provision = NR
        if ($0 == "update-grub") grub = NR
        if ($0 == "grep -q '\''console=hvc0 fsck.repair=yes oops=panic panic=0'\'' /boot/grub/grub.cfg") check = NR
        next
    }
    $0 == "--upload" {
        getline
        if ($0 ~ /\/guest\/image\/grub-hamn\.cfg:\/etc\/default\/grub\.d\/90-hamn\.cfg$/) settings = NR
        next
    }
    $0 == "--chmod" {
        getline
        if ($0 == "0644:/etc/default/grub.d/90-hamn.cfg") mode = NR
        next
    }
    END { exit !(provision > 0 && settings > provision && mode > settings && grub > mode && check > grub) }
' "$VIRT_ARGUMENTS" || {
    echo "FAIL: guest image builder must install and verify its kernel command line after provisioning" >&2
    exit 1
}

# The root fstab rewrite and the periodic trim that replaces online discard
# are also part of the provisioned image, before the baseline (the slim
# script is uploaded only after it).
awk '
    $0 == "--run-command" {
        getline
        if ($0 == "bash /tmp/hamn-image-provision.sh") provision = NR
        if ($0 == "bash /tmp/hamn-root-fstab.sh /etc/fstab") rewrite = NR
        if ($0 == "rm -f /tmp/hamn-root-fstab.sh") remove = NR
        if ($0 == "systemctl enable fstrim.timer") timer = NR
        next
    }
    $0 == "--upload" {
        getline
        if ($0 ~ /:\/tmp\/hamn-root-fstab\.sh$/) upload = NR
        if ($0 ~ /\/guest\/image\/slim-guest\.sh:\/root\/hamn-image-slim\.sh$/) slim = NR
        next
    }
    END { exit !(provision > 0 && upload > provision && rewrite > upload && remove > rewrite && timer > remove && slim > timer) }
' "$VIRT_ARGUMENTS" || {
    echo "FAIL: guest image builder must rewrite the root fstab and enable fstrim.timer before the baseline" >&2
    exit 1
}

# The uploaded rewrite turns Ubuntu's own fstab (the fixture is what
# livecd-rootfs ubuntu/noble writes) into exactly the fstab that
# test_verify_image_contract.sh accepts, in place, keeping the file's mode.
FIXTURES=$GUEST_ROOT/tests/fixtures
UBUNTU_FSTAB=$FIXTURES/ubuntu-24.04-cloudimg.fstab
EXPECTED_FSTAB=$FIXTURES/hamn-guest.fstab
test -f "$ROOT_FSTAB_SCRIPT"
FSTAB=$WORK/fstab
cp "$UBUNTU_FSTAB" "$FSTAB"
chmod 0640 "$FSTAB"
bash "$ROOT_FSTAB_SCRIPT" "$FSTAB"
cmp "$EXPECTED_FSTAB" "$FSTAB"
[ -n "$(find "$FSTAB" -perm 0640)" ]
# Comments and blank lines are kept and are not entries.
{ printf '#LABEL=cloudimg-rootfs / ext4 discard 0 1\n\t#LABEL=cloudimg-rootfs / ext4 discard 0 1\n\n'; cat "$UBUNTU_FSTAB"; } >"$FSTAB"
bash "$ROOT_FSTAB_SCRIPT" "$FSTAB"
{ printf '#LABEL=cloudimg-rootfs / ext4 discard 0 1\n\t#LABEL=cloudimg-rootfs / ext4 discard 0 1\n\n'; cat "$EXPECTED_FSTAB"; } |
    cmp - "$FSTAB"

# Any other base fstab fails the build and is left as it was.
reject_base_fstab() {
    local case=$1
    cat >"$FSTAB"
    cp "$FSTAB" "$WORK/fstab.before"
    if bash "$ROOT_FSTAB_SCRIPT" "$FSTAB" 2>"$WORK/fstab.err"; then
        echo "FAIL: root fstab rewrite accepted $case" >&2
        exit 1
    fi
    grep -Fq "unexpected base image fstab: $FSTAB" "$WORK/fstab.err"
    cmp "$WORK/fstab.before" "$FSTAB"
}
reject_base_fstab 'an already rewritten fstab' <"$EXPECTED_FSTAB"
reject_base_fstab 'other root options' < <(sed '1s/commit=30/commit=5/' "$UBUNTU_FSTAB")
reject_base_fstab 'a root that is not ext4' < <(sed '1s/ext4/xfs/' "$UBUNTU_FSTAB")
reject_base_fstab 'no root entry' < <(sed 1d "$UBUNTU_FSTAB")
reject_base_fstab 'two root entries' < <(cat "$UBUNTU_FSTAB"; sed -n 1p "$UBUNTU_FSTAB")
reject_base_fstab 'discard on /boot' < <(sed 's/defaults/defaults,discard/' "$UBUNTU_FSTAB")
reject_base_fstab 'discard on /boot/efi' < <(sed 's/umask=0077/discard,umask=0077/' "$UBUNTU_FSTAB")
reject_base_fstab 'an empty fstab' </dev/null
if bash "$ROOT_FSTAB_SCRIPT" "$WORK/missing-fstab" 2>"$WORK/fstab.err"; then
    echo "FAIL: root fstab rewrite accepted a missing fstab" >&2
    exit 1
fi
[ ! -e "$WORK/missing-fstab" ]

grep -Fxq 'guest/Makefile' "$ARCHIVE_LIST"
grep -Fxq 'vendor/cjson/cJSON.c' "$ARCHIVE_LIST"
if grep -Eq '(^|/)shared(/|$)|untracked-input' "$ARCHIVE_LIST"; then
    echo "FAIL: untracked shared input was archived into the guest image" >&2
    exit 1
fi
grep -v '/$' "$ARCHIVE_LIST" | LC_ALL=C sort >"$WORK/archive-files"
git -C "$REPO" ls-tree -r --name-only HEAD -- guest vendor |
    LC_ALL=C sort >"$WORK/tracked-files"
diff -u "$WORK/tracked-files" "$WORK/archive-files"

echo "PASS: tracked immutable sources, configured compaction, and invalid image publication rejection"
