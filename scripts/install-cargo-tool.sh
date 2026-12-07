#!/bin/sh
# Install a cargo subcommand's release binary at <dest> for the platform this
# script runs on, after checking the archive against its pinned SHA-256.
# <url> names the archive with {target} where the platform's target triple
# goes; the archive holds the binary <name> at its top level.
# Usage: install-cargo-tool.sh <name> <url> <dest> <sha256 linux amd64> <sha256 linux arm64> <sha256 darwin>
set -eu

name=$1
url=$2
dest=$3
case "$(uname -s)/$(uname -m)" in
  Darwin/*) target=universal-apple-darwin; sha=$6 ;;
  Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-gnu; sha=$5 ;;
  Linux/x86_64) target=x86_64-unknown-linux-gnu; sha=$4 ;;
  *) echo "$name: unsupported platform $(uname -s)/$(uname -m)" >&2; exit 1 ;;
esac

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

archive_url=$(printf '%s' "$url" | sed "s/{target}/$target/g")
echo "Downloading $name for $target"
curl -LsSf -o "$tmp/archive.tar.gz" "$archive_url"

if command -v sha256sum >/dev/null; then
  actual=$(sha256sum "$tmp/archive.tar.gz" | cut -d' ' -f1)
else
  actual=$(shasum -a 256 "$tmp/archive.tar.gz" | cut -d' ' -f1)
fi
if [ "$actual" != "$sha" ]; then
  echo "$name: checksum mismatch for $target: got $actual" >&2
  exit 1
fi

tar xzf "$tmp/archive.tar.gz" -C "$tmp" "$name"
chmod +x "$tmp/$name"
mkdir -p "$(dirname "$dest")"
mv "$tmp/$name" "$dest"
