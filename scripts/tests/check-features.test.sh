#!/usr/bin/env bash
# Tests for make check-features: cargo-hack's --no-dev-deps rewrites each
# Cargo.toml while it runs, so the check must run on a copy of the tree and
# leave the checkout alone. A stub stands in for cargo-hack.
#
# Usage: check-features.test.sh

set -uo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
workdir="$(mktemp -d)"
trap 'rm -rf "${workdir}"' EXIT

passed=0
failed=0

ok() { printf '  ok    %s\n' "$1"; passed=$((passed + 1)); }
bad() { printf '  FAIL  %s\n%s\n' "$1" "$2"; failed=$((failed + 1)); }

# The stub records where it ran and edits the manifest there, as
# --no-dev-deps does.
stub="${workdir}/cargo-hack"
cat > "${stub}" <<STUB
#!/usr/bin/env bash
pwd > "${workdir}/ran-in"
printf '%s\n' "\$*" > "${workdir}/args"
printf '\n# edited by the check\n' >> Cargo.toml
STUB
chmod +x "${stub}"

echo "check-features"

cp "${repo}/Cargo.toml" "${workdir}/Cargo.toml.orig"
before="$(git -C "${repo}" hash-object Cargo.toml)"
out="$(make -C "${repo}" --no-print-directory check-features \
  AURA_AUTO_DOWNLOAD=false ENABLE_DOCKER= CARGO_HACK="${stub}" \
  TARGET_DIR="${workdir}/target" 2>&1)"
status=$?
after="$(git -C "${repo}" hash-object Cargo.toml)"

if [ "${status}" = 0 ]; then ok "the check runs"; else bad "the check runs" "${out}"; fi

if [ "${before}" = "${after}" ]; then
  ok "the checkout's Cargo.toml is untouched"
else
  # Undo the stub's edit so a failing run leaves the checkout as it was.
  cp "${workdir}/Cargo.toml.orig" "${repo}/Cargo.toml"
  bad "the checkout's Cargo.toml is untouched" "the stub's edit reached ${repo}/Cargo.toml"
fi

ran_in="$(cat "${workdir}/ran-in" 2>/dev/null)"
if [ -n "${ran_in}" ] && [ "${ran_in}" != "${repo}" ] && [ -f "${ran_in}/Cargo.toml" ]; then
  ok "cargo-hack runs in a copy of the tree"
else
  bad "cargo-hack runs in a copy of the tree" "ran in: ${ran_in:-nowhere}"
fi

if grep -q -- '--feature-powerset --no-dev-deps' "${workdir}/args" 2>/dev/null; then
  ok "cargo-hack gets the powerset arguments"
else
  bad "cargo-hack gets the powerset arguments" "args: $(cat "${workdir}/args" 2>/dev/null)"
fi

# The scratch dir is emptied first, so the checkout and its parents are
# refused as one.
for dir in "${repo}" "$(dirname "${repo}")"; do
  if "${repo}/scripts/check-features.sh" "${dir}" true 2>/dev/null; then
    bad "refuses ${dir} as the scratch dir" "it ran"
  else
    ok "refuses $(basename "${dir}") as the scratch dir"
  fi
done

printf '%d passed, %d failed\n' "${passed}" "${failed}"
[ "${failed}" = 0 ]
