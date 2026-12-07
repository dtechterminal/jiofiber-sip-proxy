#!/bin/sh
# Downloads the 3GPP EVS floating-point reference code (TS 26.443) that the proxy compiles
# in, into third_party/evs/c-code (or the directory given as the first argument).
set -eu
URL=https://www.3gpp.org/ftp/Specs/archive/26_series/26.443/26443-j00.zip
SHA256=0186e1c977927c5c67449b72abeba985eed80772102f7eaa48128119d9a17d27
DEST=${1:-third_party/evs}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
curl -fsSL --retry 3 "$URL" -o "$tmp/evs.zip"
if command -v sha256sum >/dev/null; then
    echo "$SHA256  $tmp/evs.zip" | sha256sum -c - >/dev/null
else
    echo "$SHA256  $tmp/evs.zip" | shasum -a 256 -c - >/dev/null
fi
unzip -q "$tmp/evs.zip" -d "$tmp/spec"
unzip -q "$tmp"/spec/*ANSI-C_source_code.zip -d "$tmp/code"
rm -rf "$DEST/c-code"
mkdir -p "$DEST"
mv "$tmp/code/c-code" "$DEST/c-code"
echo "EVS reference code in $DEST/c-code"
