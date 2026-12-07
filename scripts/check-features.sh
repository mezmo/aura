#!/usr/bin/env bash
# Run a feature check on a copy of the working tree.
#
#   scripts/check-features.sh <scratch dir> <command> [args...]
#
# cargo-hack's --no-dev-deps rewrites every Cargo.toml while it runs and
# restores it at the end, which would undo an edit made to the checkout in
# that window and leave its own edit behind when killed. So the tracked and
# untracked, not ignored, files are copied into <scratch dir>, emptied first,
# and the command runs there. The build output stays in the checkout's
# target directory (CARGO_TARGET_DIR, default <root>/target), so the copy
# reuses its cache.
set -euo pipefail

if (($# < 2)); then
  echo "usage: check-features.sh <scratch dir> <command> [args...]" >&2
  exit 2
fi

root=$(cd "$(dirname "$0")/.." && pwd)
scratch=$1
shift

# The scratch dir is emptied, so it must be a dedicated directory: never the
# checkout, a parent of it, or the filesystem root.
mkdir -p "$scratch"
scratch=$(cd "$scratch" && pwd)
case "$root/" in
  "$scratch"/*)
    echo "check-features: scratch dir $scratch holds the checkout" >&2
    exit 2
    ;;
esac
if [[ $scratch == / ]]; then
  echo "check-features: scratch dir is /" >&2
  exit 2
fi

find "$scratch" -mindepth 1 -delete
# A tracked file deleted in the checkout is listed but absent; skip it.
git -C "$root" ls-files -z --cached --others --exclude-standard \
  | while IFS= read -r -d '' f; do
    [[ -e $root/$f || -L $root/$f ]] && printf '%s\0' "$f"
  done \
  | (cd "$root" && tar --null -T - -cf -) \
  | tar -xf - -C "$scratch"

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target}
# A command named by a relative path (.bin/cargo-hack-...) is relative to
# the checkout, not to the copy.
command=$1
shift
if [[ $command == */* && $command != /* ]]; then
  command=$root/$command
fi
cd "$scratch"
"$command" "$@"
