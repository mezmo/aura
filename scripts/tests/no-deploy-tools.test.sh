#!/usr/bin/env bash
# The default script suites (scripts/tests/*.test.sh, run by make
# test-scripts) need bash, git, make and coreutils only. This runs each
# other suite with docker, helm, ruby, promtool and jq replaced by commands
# that fail, so a suite that reaches for one fails here. Suites that need
# them live in scripts/tests/deploy/ and run with make test-lint-deploy.
#
# Usage: no-deploy-tools.test.sh

set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
workdir="$(mktemp -d)" || exit 1
[ -n "${workdir}" ] && [ -d "${workdir}" ] || exit 1
trap 'rm -rf "${workdir}"' EXIT

for tool in docker helm ruby promtool jq; do
  printf '#!/bin/sh\necho "%s is not available to the default suites" >&2\nexit 127\n' \
    "${tool}" > "${workdir}/${tool}"
  chmod +x "${workdir}/${tool}"
done

passed=0
failed=0

echo "default suites without deployment tools"
for suite in "${here}"/*.test.sh; do
  name="$(basename "${suite}")"
  [ "${name}" = "no-deploy-tools.test.sh" ] && continue
  if out="$(PATH="${workdir}:${PATH}" "${suite}" 2>&1)"; then
    printf '  ok    %s\n' "${name}"
    passed=$((passed + 1))
  else
    printf '  FAIL  %s\n%s\n' "${name}" "${out}"
    failed=$((failed + 1))
  fi
done

printf '%d passed, %d failed\n' "${passed}" "${failed}"
[ "${failed}" = 0 ]
