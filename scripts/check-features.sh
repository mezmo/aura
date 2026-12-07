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
# target directory (CARGO_TARGET_DIR, default <root>/target, a relative
# one taken from <root>), so the copy reuses its cache.
set -euo pipefail

if (($# < 2)); then
  echo "usage: check-features.sh <scratch dir> <command> [args...]" >&2
  exit 2
fi

refuse() {
  echo "check-features: $*" >&2
  exit 2
}

# Both paths are resolved through every symlink before they are compared:
# a scratch dir that is a link to the checkout, or sits under a linked
# target directory, is the directory it resolves to.
root=$(cd "$(dirname "$0")/.." && pwd -P)
scratch=$1
shift
mkdir -p "$scratch"
scratch=$(cd "$scratch" && pwd -P)

# The scratch dir is emptied, so it must be this script's own: never the
# checkout or a directory holding it, and, once it has content, only a
# directory an earlier run marked.
marker=$scratch/.check-features-scratch
case "$root/" in
  "$scratch"/*) refuse "scratch dir $scratch holds the checkout" ;;
esac
if [[ ! -f $marker || -L $marker ]] \
  && [[ -n $(find "$scratch" -mindepth 1 -print -quit) ]]; then
  refuse "scratch dir $scratch has content this script did not put there; empty it or name another"
fi

: > "$marker"
find "$scratch" -mindepth 1 ! -path "$marker" -delete
# A tracked file deleted in the checkout is listed but absent; skip it.
# An `if`, not `&&`: a skipped last file must not fail the loop.
git -C "$root" ls-files -z --cached --others --exclude-standard \
  | while IFS= read -r -d '' f; do
    if [[ -e $root/$f || -L $root/$f ]]; then
      printf '%s\0' "$f"
    fi
  done \
  | (cd "$root" && tar --null -T - -cf -) \
  | tar -xf - -C "$scratch"

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$root/target}
# A relative target dir names a directory under the checkout root; the
# command runs in the copy, where it would name another one.
if [[ $CARGO_TARGET_DIR != /* ]]; then
  CARGO_TARGET_DIR=$root/$CARGO_TARGET_DIR
fi
# A command named by a relative path (.bin/cargo-hack-...) is relative to
# the checkout, not to the copy.
command=$1
shift
if [[ $command == */* && $command != /* ]]; then
  command=$root/$command
fi
cd "$scratch"
"$command" "$@"
