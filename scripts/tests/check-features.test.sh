#!/usr/bin/env bash
# Tests for scripts/check-features.sh: cargo-hack's --no-dev-deps rewrites
# each Cargo.toml while it runs, so the check runs on a copy of the tree,
# and the scratch dir it empties for that copy must be its own.
#
# Every case runs a copy of the script inside a throwaway checkout under
# the test's temp dir, with a stub for cargo-hack. Nothing here writes to,
# or runs a deleting command against, the checkout the suite lives in: a
# script that lost a guard empties the throwaway.
#
# Usage: check-features.test.sh

set -uo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
workdir="$(mktemp -d)" || exit 1
[ -n "${workdir}" ] && [ -d "${workdir}" ] || exit 1
workdir="$(cd "${workdir}" && pwd -P)" || exit 1
trap 'rm -rf "${workdir}"' EXIT

passed=0
failed=0

ok() { printf '  ok    %s\n' "$1"; passed=$((passed + 1)); }
bad() { printf '  FAIL  %s\n%s\n' "$1" "$2"; failed=$((failed + 1)); }

# The throwaway checkout: a git repository holding the script, a manifest,
# an untracked file and an ignored one.
outer="${workdir}/outer"
checkout="${outer}/checkout"
new_checkout() {
  rm -rf "${outer}"
  mkdir -p "${checkout}/scripts"
  git -C "${checkout}" init -q
  cp "${repo}/scripts/check-features.sh" "${checkout}/scripts/"
  printf '[workspace]\n' > "${checkout}/Cargo.toml"
  printf 'ignored.txt\n' > "${checkout}/.gitignore"
  printf 'untracked\n' > "${checkout}/notes.txt"
  printf 'ignored\n' > "${checkout}/ignored.txt"
}
checkout_intact() {
  [ "$(cat "${checkout}/Cargo.toml" 2>/dev/null)" = "[workspace]" ] \
    && [ -f "${checkout}/notes.txt" ] \
    && [ -f "${checkout}/ignored.txt" ] \
    && [ -d "${checkout}/.git" ]
}

# The stub records where it ran and edits the manifest there, as
# --no-dev-deps does.
stub="${workdir}/cargo-hack"
cat > "${stub}" <<STUB
#!/usr/bin/env bash
pwd -P > "${workdir}/ran-in"
printf '%s\n' "\$*" > "${workdir}/args"
printf '%s\n' "\${CARGO_TARGET_DIR:-}" > "${workdir}/target-dir"
printf '\n# edited by the check\n' >> Cargo.toml
STUB
chmod +x "${stub}"

# refused <name> <scratch dir>: the script exits non-zero without running
# the command, and the throwaway checkout keeps every file.
refused() {
  local name="$1" scratch="$2" out
  rm -f "${workdir}/ran-in"
  if out="$("${checkout}/scripts/check-features.sh" "${scratch}" "${stub}" 2>&1)"; then
    bad "${name}" "it ran: ${out}"
  elif [ -e "${workdir}/ran-in" ]; then
    bad "${name}" "the command ran"
  elif ! checkout_intact; then
    bad "${name}" "the checkout lost files: $(ls -A "${checkout}" 2>&1)"
  else
    ok "${name}"
  fi
}

echo "check-features"

new_checkout
scratch="${workdir}/scratch"
out="$("${checkout}/scripts/check-features.sh" "${scratch}" "${stub}" one two 2>&1)"
status=$?
if [ "${status}" = 0 ]; then ok "the check runs"; else bad "the check runs" "${out}"; fi

if checkout_intact; then
  ok "the checkout's Cargo.toml is untouched"
else
  bad "the checkout's Cargo.toml is untouched" "$(cat "${checkout}/Cargo.toml" 2>&1)"
fi

ran_in="$(cat "${workdir}/ran-in" 2>/dev/null)"
if [ "${ran_in}" = "${scratch}" ] && grep -q 'edited by the check' "${scratch}/Cargo.toml"; then
  ok "the command runs in a copy of the tree"
else
  bad "the command runs in a copy of the tree" "ran in: ${ran_in:-nowhere}"
fi

if [ "$(cat "${workdir}/args" 2>/dev/null)" = "one two" ]; then
  ok "the command gets its arguments"
else
  bad "the command gets its arguments" "args: $(cat "${workdir}/args" 2>/dev/null)"
fi

if [ -f "${scratch}/notes.txt" ] && [ ! -e "${scratch}/ignored.txt" ]; then
  ok "the copy holds untracked files and no ignored ones"
else
  bad "the copy holds untracked files and no ignored ones" "$(ls -A "${scratch}" 2>&1)"
fi

# A killed run leaves its edit in the copy; the next run starts clean.
printf 'left behind\n' > "${scratch}/stale.txt"
out="$("${checkout}/scripts/check-features.sh" "${scratch}" "${stub}" 2>&1)"
status=$?
if [ "${status}" = 0 ] && [ ! -e "${scratch}/stale.txt" ] \
  && [ "$(grep -c 'edited by the check' "${scratch}/Cargo.toml")" = 1 ]; then
  ok "a second run empties the scratch dir it made"
else
  bad "a second run empties the scratch dir it made" "${out}"
fi

# A tracked file deleted from disk is skipped, even as the last file git
# lists: the copy pipeline must not fail on it.
new_checkout
printf 'gone\n' > "${checkout}/zzz-deleted.txt"
git -C "${checkout}" add zzz-deleted.txt
rm "${checkout}/zzz-deleted.txt"
last="$(git -C "${checkout}" ls-files -z --cached --others --exclude-standard \
  | tr '\0' '\n' | tail -n 1)"
rm -f "${workdir}/ran-in"
out="$("${checkout}/scripts/check-features.sh" "${workdir}/scratch-deleted" "${stub}" 2>&1)"
status=$?
if [ "${last}" = "zzz-deleted.txt" ] && [ "${status}" = 0 ] \
  && [ -e "${workdir}/ran-in" ] && [ -f "${workdir}/scratch-deleted/notes.txt" ] \
  && [ ! -e "${workdir}/scratch-deleted/zzz-deleted.txt" ]; then
  ok "a tracked file deleted from disk, listed last, is skipped"
else
  bad "a tracked file deleted from disk, listed last, is skipped" \
    "last listed: ${last}; exit ${status}: ${out}"
fi

# CARGO_TARGET_DIR: unset is <root>/target; a relative one names a
# directory under the checkout root, not under the copy the command runs
# in; an absolute one stays as given.
new_checkout
target_dir_is() {
  local name="$1" want="$2" got
  got="$(cat "${workdir}/target-dir" 2>/dev/null)"
  if [ "${got}" = "${want}" ]; then
    ok "${name}"
  else
    bad "${name}" "CARGO_TARGET_DIR: ${got:-unset}, want ${want}"
  fi
}
(cd "${checkout}" && env -u CARGO_TARGET_DIR \
  scripts/check-features.sh "${workdir}/scratch-target" "${stub}") >/dev/null 2>&1
target_dir_is "an unset target dir is the checkout's target" "${checkout}/target"
(cd "${checkout}" && CARGO_TARGET_DIR=build/out \
  scripts/check-features.sh "${workdir}/scratch-target" "${stub}") >/dev/null 2>&1
target_dir_is "a relative target dir is under the checkout root" \
  "${checkout}/build/out"
(cd "${checkout}" && CARGO_TARGET_DIR="${workdir}/abs-target" \
  scripts/check-features.sh "${workdir}/scratch-target" "${stub}") >/dev/null 2>&1
target_dir_is "an absolute target dir stays" "${workdir}/abs-target"

# The scratch dir is emptied, so anything that is, or holds, the checkout
# is refused, however the path is spelled.
new_checkout
refused "refuses the checkout as the scratch dir" "${checkout}"
new_checkout
refused "refuses the checkout's parent as the scratch dir" "${outer}"
new_checkout
ln -s "${checkout}" "${workdir}/link-to-checkout"
refused "refuses a link to the checkout" "${workdir}/link-to-checkout"
new_checkout
ln -s "${outer}" "${workdir}/link-to-parent"
refused "refuses a link to the checkout's parent" "${workdir}/link-to-parent"
new_checkout
refused "refuses the checkout under a linked directory" "${workdir}/link-to-parent/checkout"

# A linked target directory: the scratch dir sits under a link that leads
# into the checkout, as target/check-features does when target is a link.
new_checkout
mkdir "${checkout}/src"
printf 'fn main() {}\n' > "${checkout}/src/main.rs"
ln -s "${checkout}" "${workdir}/target"
refused "refuses a scratch dir a linked target puts in the checkout" "${workdir}/target/src"
if [ -f "${checkout}/src/main.rs" ]; then
  ok "the checkout's directory under the link keeps its files"
else
  bad "the checkout's directory under the link keeps its files" "src/main.rs is gone"
fi

# A directory with content the script did not put there is not its own.
new_checkout
mkdir "${workdir}/someone-elses"
printf 'keep me\n' > "${workdir}/someone-elses/data.txt"
refused "refuses a directory with content of its own" "${workdir}/someone-elses"
if [ -f "${workdir}/someone-elses/data.txt" ]; then
  ok "that directory keeps its content"
else
  bad "that directory keeps its content" "data.txt is gone"
fi

# make check-features hands cargo-hack to the script; -n prints the recipe
# and runs nothing.
recipe="$(make -C "${repo}" --no-print-directory -n check-features \
  AURA_AUTO_DOWNLOAD=false ENABLE_DOCKER= CARGO_HACK=cargo-hack-stub \
  TARGET_DIR=target 2>&1)"
if printf '%s\n' "${recipe}" | grep -qF -- 'scripts/check-features.sh target/check-features' \
  && printf '%s\n' "${recipe}" \
  | grep -qF -- 'cargo-hack-stub check --workspace --feature-powerset --no-dev-deps'; then
  ok "make check-features runs cargo-hack through the script"
else
  bad "make check-features runs cargo-hack through the script" "${recipe}"
fi

printf '%d passed, %d failed\n' "${passed}" "${failed}"
[ "${failed}" = 0 ]
