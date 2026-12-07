#!/usr/bin/env bash
# Tests for lint-deploy.sh: the repository itself, then throwaway trees
# holding a copy of its chart and dashboards with one fault each.
#
# Needs what lint-deploy.sh needs (ruby, helm, promtool, or docker for
# them) and jq, so it runs with make test-lint-deploy, not make
# test-scripts.
#
# Usage: lint-deploy.test.sh

set -uo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
SCRIPT="${repo}/scripts/lint-deploy.sh"
workdir="$(mktemp -d)" || exit 1
[ -n "${workdir}" ] && [ -d "${workdir}" ] || exit 1
trap 'rm -rf "${workdir}"' EXIT

passed=0
failed=0

# A tree with the repository's chart and dashboards and one compose file
# whose only port binds loopback.
new_tree() {
  local dir="${workdir}/$1"
  mkdir -p "${dir}/compose" "${dir}/deployment"
  cp -R "${repo}/deployment/helm" "${repo}/deployment/grafana" "${dir}/deployment/"
  cat > "${dir}/compose/base.yml" <<'YAML'
services:
  example:
    image: example.test/app:1
    ports:
      - "127.0.0.1:${EXAMPLE_PORT:-8080}:8080"
YAML
  printf '%s' "${dir}"
}

# expect NAME DIR WANT_EXIT [TEXT]: the lint over DIR exits WANT_EXIT and,
# when TEXT is given, prints it.
expect() {
  local name="$1" dir="$2" want="$3" text="${4:-}"
  local out; out="$(DEPLOY_LINT_ROOT="${dir}" "${SCRIPT}" 2>&1)"
  local got=$?
  if [ "${got}" = "${want}" ] && { [ -z "${text}" ] || grep -qF -- "${text}" <<< "${out}"; }; then
    printf '  ok    %s\n' "${name}"
    passed=$((passed + 1))
  else
    printf '  FAIL  %s (want exit %s and %s, got %s)\n%s\n' \
      "${name}" "${want}" "${text:-any output}" "${got}" "${out}"
    failed=$((failed + 1))
  fi
}

# set_first_expr DIR EXPR: the overview dashboard's first panel expression
# becomes EXPR.
set_first_expr() {
  local file="$1/deployment/grafana/aura-overview.json"
  jq --arg e "$2" '[paths(type == "object" and has("expr"))][0] as $p
    | setpath($p + ["expr"]; $e)' "${file}" > "$1/ov.json"
  mv "$1/ov.json" "${file}"
}

echo "lint-deploy.sh"

expect "the repository passes" "${repo}" 0

r="$(new_tree clean)"
expect "a clean tree passes" "$r" 0 "ok: promql: 2 dashboards parse"

r="$(new_tree all-interfaces)"
printf '      - "9090:9090"\n' >> "$r/compose/base.yml"
expect "a port on every interface" "$r" 1 \
  'compose/base.yml:6: services.example publishes "9090:9090"'

r="$(new_tree bare-port)"
printf '      - 9090\n' >> "$r/compose/base.yml"
expect "a container-only port" "$r" 1 'publishes "9090"'

r="$(new_tree prefix)"
printf '      - "127.0.0.10:9090:9090"\n' >> "$r/compose/base.yml"
expect "an address that only starts like loopback" "$r" 1 '127.0.0.10'

r="$(new_tree long-open)"
printf '      - target: 9090\n        published: "9090"\n' >> "$r/compose/base.yml"
expect "long syntax without host_ip" "$r" 1 "host_ip unset"

r="$(new_tree long-loopback)"
printf '      - target: 9090\n        host_ip: 127.0.0.1\n' >> "$r/compose/base.yml"
expect "long syntax on loopback" "$r" 0

r="$(new_tree compose-dup)"
printf '    image: example.test/other:1\n' >> "$r/compose/base.yml"
expect "a compose key twice" "$r" 1 \
  "compose/base.yml:6: duplicate key services.example.image (first at line 3)"

r="$(new_tree compose-broken)"
printf 'services: [\n' > "$r/compose/base.yml"
expect "a compose file that does not parse" "$r" 1 "compose/base.yml:"

r="$(new_tree values-dup)"
printf '\nreplicaCount: 7\n' >> "$r/deployment/helm/aura/values.yaml"
expect "a values key twice" "$r" 1 "duplicate key replicaCount"

r="$(new_tree template-dup)"
pdb="$r/deployment/helm/aura/templates/pdb.yaml"
awk '/^{{- end }}$/ { print "  maxUnavailable: 2" } { print }' "${pdb}" > "$r/pdb.yaml"
mv "$r/pdb.yaml" "${pdb}"
expect "a rendered key twice, behind an optional resource" "$r" 1 \
  "duplicate key spec.maxUnavailable"

r="$(new_tree promql-bad)"
jq '(.. | objects | select(has("expr")) | .expr) |= "sum(rate(x[" + . + "))"' \
  "$r/deployment/grafana/aura-overview.json" > "$r/ov.json"
mv "$r/ov.json" "$r/deployment/grafana/aura-overview.json"
expect "an expression promtool rejects" "$r" 1 \
  "deployment/grafana/aura-overview.json has an expression promtool rejects"

r="$(new_tree promql-vars)"
# shellcheck disable=SC2016 # Grafana variables, not shell ones
set_first_expr "$r" 'rate(x{a=~"$instance"}[${__interval}]) + rate(x[$__range])'
expect "interval variables parse as durations" "$r" 0

r="$(new_tree promql-unknown-var)"
# shellcheck disable=SC2016
set_first_expr "$r" 'rate(x[$__range_s])'
expect "a variable that is not a duration stays" "$r" 1 "panel_expr_0"

printf '%d passed, %d failed\n' "${passed}" "${failed}"
[ "${failed}" = 0 ]
