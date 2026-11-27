#!/bin/sh
# One-shot, runs as root before redroid starts: creates the bridge's ADB key, authorises it in
# the Android volume, and hands the state volume to the uid the bridge runs as.
set -eu

fail() { echo "init: $*" >&2; exit 1; }

[ -d /state ] && [ -d /android ] || fail "expected volumes at /state and /android"
case "${KAKAO_UID:-}" in
	"") ;;
	*[!0-9]* | 0) fail "KAKAO_UID must be a positive number (or empty before KakaoTalk is installed)" ;;
esac

[ -f /state/adbkey ] || adb keygen /state/adbkey
[ -s /state/adbkey.pub ] || fail "adb keygen produced no public key"

mkdir -p /android/misc/adb
{
	cat /state/adbkey.pub
	echo
	if [ -n "${OPERATOR_ADBKEY_PUB:-}" ]; then printf '%s\n' "$OPERATOR_ADBKEY_PUB"; fi
} >/android/misc/adb/adb_keys
# system:shell, as adbd expects
chown 1000:2000 /android/misc/adb /android/misc/adb/adb_keys
chmod 2750 /android/misc/adb
chmod 0640 /android/misc/adb/adb_keys

chmod 0600 /state/adbkey
if [ -n "${KAKAO_UID:-}" ]; then
	chown -R "$KAKAO_UID:$KAKAO_UID" /state
fi
