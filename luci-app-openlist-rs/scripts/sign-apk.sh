#!/bin/sh

# Sign .apk packages with an RSA private key using apk-tools.
# Intended for CI (Alpine container); local use requires apk-tools installed.
#
# Usage: sign-apk.sh <private-key.pem> <apk-file> [apk-file ...]
#
# The public key must be distributed to devices via /etc/apk/keys/; signing
# alone does not make a package trusted.

set -eu

KEY="$1"
shift

if [ "$#" -eq 0 ]; then
	printf 'usage: sign-apk.sh <private-key.pem> <apk-file> [apk-file ...]\n' >&2
	exit 1
fi

if [ ! -r "$KEY" ]; then
	printf 'signing key not readable: %s\n' "$KEY" >&2
	exit 1
fi

if ! command -v apk >/dev/null 2>&1; then
	printf 'apk-tools not found; run this script in an Alpine environment\n' >&2
	exit 1
fi

for APK in "$@"; do
	if [ ! -f "$APK" ]; then
		printf 'apk file not found: %s\n' "$APK" >&2
		exit 1
	fi
	printf 'signing %s\n' "$APK"
	apk adbsign --sign-key "$KEY" "$APK"
done
