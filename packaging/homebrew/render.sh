#!/bin/sh
# Render packaging/homebrew/totality.rb.in with real release checksums.
# The release workflow uses this and attaches the result; a tap maintainer can
# run it by hand after downloading SHA256SUMS.
#
# Usage: render.sh VERSION SHA256SUMS
#   VERSION      release version, with or without a leading v
#   SHA256SUMS   the combined checksum file from the GitHub release

set -eu

if [ "$#" -ne 2 ]; then
    printf 'usage: %s VERSION SHA256SUMS\n' "$0" >&2
    exit 2
fi

version="${1#v}"
sums="$2"
here="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
template="${here}/totality.rb.in"

[ -f "$sums" ] || {
    printf 'error: %s does not exist\n' "$sums" >&2
    exit 1
}

checksum() {
    awk -v artifact="$1" '
        {
            name = $2
            sub(/^\*/, "", name)
            if (name == artifact) {
                print $1
                exit
            }
        }
    ' "$sums"
}

linux_x86_64="$(checksum "tot-v${version}-x86_64-unknown-linux-musl.tar.gz")"
linux_aarch64="$(checksum "tot-v${version}-aarch64-unknown-linux-musl.tar.gz")"
macos_x86_64="$(checksum "tot-v${version}-x86_64-apple-darwin.tar.gz")"
macos_aarch64="$(checksum "tot-v${version}-aarch64-apple-darwin.tar.gz")"

for value in "$linux_x86_64" "$linux_aarch64" "$macos_x86_64" "$macos_aarch64"; do
    case "$value" in
        "" | *[!0-9a-fA-F]*) printf 'error: missing or malformed SHA-256 in %s\n' "$sums" >&2; exit 1 ;;
    esac
    [ "${#value}" -eq 64 ] || {
        printf 'error: SHA-256 values must be 64 hex characters\n' >&2
        exit 1
    }
done

rendered="$(
    sed \
        -e "s/__VERSION__/${version}/g" \
        -e "s/__SHA256_LINUX_X86_64__/${linux_x86_64}/g" \
        -e "s/__SHA256_LINUX_AARCH64__/${linux_aarch64}/g" \
        -e "s/__SHA256_MACOS_X86_64__/${macos_x86_64}/g" \
        -e "s/__SHA256_MACOS_AARCH64__/${macos_aarch64}/g" \
        "$template"
)"

if printf '%s\n' "$rendered" | grep -q '__[A-Z0-9_]*__'; then
    printf 'error: unreplaced placeholder in %s\n' "$template" >&2
    exit 1
fi

printf '%s\n' "$rendered"
