#!/usr/bin/env bash
# Loads the binder kernel module redroid needs, now and at every boot. Ubuntu 24.04 only.
set -euo pipefail

fail() { echo "setup-host: $*" >&2; exit 1; }

[[ $# -eq 0 ]] || fail "takes no arguments"
[[ $EUID -eq 0 ]] || fail "run as root"
# shellcheck source=/dev/null
. /etc/os-release
[[ ${ID:-} == ubuntu && ${VERSION_ID:-} == 24.04 ]] || fail "expected Ubuntu 24.04, found ${PRETTY_NAME:-unknown}"

apt-get update
apt-get install -y "linux-modules-extra-$(uname -r)"

echo 'options binder_linux devices="binder,hwbinder,vndbinder"' >/etc/modprobe.d/redroid.conf
echo 'binder_linux' >/etc/modules-load.d/redroid.conf

# A module loaded earlier without the options keeps its old devices.
modprobe binder_linux

for device in binder hwbinder vndbinder; do
	[[ -c /dev/$device || -e /dev/binderfs/$device ]] || fail "/dev/$device is missing; reboot and run again"
done
echo "binder is ready"
echo "Kernel updates need a matching linux-modules-extra package; install linux-generic to get it automatically."
