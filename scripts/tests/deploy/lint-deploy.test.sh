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

# Anchors, aliases and merge keys: compose resolves them, so the port
# check resolves them too, and a form it cannot resolve is a finding.
# compose_file DIR: standard input becomes DIR's compose/base.yml.
compose_file() { cat > "$1/compose/base.yml"; }

r="$(new_tree merge-ports)"
compose_file "$r" <<'YAML'
x-defaults: &defaults
  ports: ["8080:8080"]
services:
  example:
    <<: *defaults
    image: example.test/app:1
YAML
expect "ports inherited through a merge key" "$r" 1 \
  'services.example publishes "8080:8080"'

r="$(new_tree merge-list)"
compose_file "$r" <<'YAML'
x-image: &image
  image: example.test/app:1
x-ports: &ports
  ports: ["8080:8080"]
services:
  example:
    <<: [*image, *ports]
YAML
expect "ports inherited through a list of merge keys" "$r" 1 \
  'services.example publishes "8080:8080"'

r="$(new_tree nested-merge)"
compose_file "$r" <<'YAML'
x-base: &base
  ports: ["8080:8080"]
x-defaults: &defaults
  <<: *base
services:
  example:
    <<: *defaults
YAML
expect "ports inherited through a merge of a merge" "$r" 1 \
  'services.example publishes "8080:8080"'

r="$(new_tree merge-override)"
compose_file "$r" <<'YAML'
x-defaults: &defaults
  ports: ["8080:8080"]
services:
  example:
    <<: *defaults
    ports: ["127.0.0.1:8080:8080"]
YAML
expect "a service's own ports win over merged ones" "$r" 0

r="$(new_tree alias-ports)"
compose_file "$r" <<'YAML'
x-ports: &open ["8080:8080"]
services:
  example:
    image: example.test/app:1
    ports: *open
YAML
expect "a ports list given by an alias" "$r" 1 \
  'services.example publishes "8080:8080"'

r="$(new_tree alias-entry)"
compose_file "$r" <<'YAML'
x-port: &open "9090:9090"
services:
  example:
    image: example.test/app:1
    ports:
      - "127.0.0.1:8080:8080"
      - *open
YAML
expect "a port entry given by an alias" "$r" 1 \
  'services.example publishes "9090:9090"'

r="$(new_tree alias-services)"
compose_file "$r" <<'YAML'
x-services: &services
  example:
    image: example.test/app:1
    ports: ["8080:8080"]
services: *services
YAML
expect "services given by an alias" "$r" 1 \
  'services.example publishes "8080:8080"'

r="$(new_tree merge-host-ip)"
compose_file "$r" <<'YAML'
x-loopback: &loopback
  host_ip: 127.0.0.1
services:
  example:
    image: example.test/app:1
    ports:
      - <<: *loopback
        target: 9090
YAML
expect "a host_ip merged into a long-syntax port" "$r" 0

r="$(new_tree merge-scalar)"
compose_file "$r" <<'YAML'
x-text: &text "8080:8080"
services:
  example:
    <<: *text
    image: example.test/app:1
YAML
expect "a merge key that is not a mapping" "$r" 1 \
  "merge key"

r="$(new_tree merge-cycle)"
compose_file "$r" <<'YAML'
x-loop: &loop
  <<: *loop
services:
  example:
    <<: *loop
YAML
expect "a merge key that refers to itself" "$r" 1 "merge key refers to itself"

r="$(new_tree unknown-alias)"
compose_file "$r" <<'YAML'
services:
  example:
    image: example.test/app:1
    ports: *missing
YAML
expect "an alias with no anchor" "$r" 1 "unknown alias *missing"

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

# Empty or malformed input is a finding, never a pass.
r="$(new_tree dashboard-empty)"
: > "$r/deployment/grafana/aura-overview.json"
expect "an empty dashboard file" "$r" 1 \
  "deployment/grafana/aura-overview.json is not one JSON object"

r="$(new_tree dashboard-two)"
printf '{}\n' >> "$r/deployment/grafana/aura-overview.json"
expect "a dashboard file with two JSON values" "$r" 1 \
  "deployment/grafana/aura-overview.json is not one JSON object"

r="$(new_tree dashboard-array)"
printf '[]\n' > "$r/deployment/grafana/aura-overview.json"
expect "a dashboard file that is a list" "$r" 1 \
  "deployment/grafana/aura-overview.json is not one JSON object"

r="$(new_tree expr-number)"
jq '[paths(type == "object" and has("expr"))][0] as $p
  | setpath($p + ["expr"]; 12)' "$r/deployment/grafana/aura-overview.json" \
  > "$r/ov.json"
mv "$r/ov.json" "$r/deployment/grafana/aura-overview.json"
expect "a numeric expr" "$r" 1 "is not a non-empty string"

r="$(new_tree expr-empty)"
set_first_expr "$r" ''
expect "an empty expr" "$r" 1 "is not a non-empty string"

r="$(new_tree compose-empty)"
: > "$r/compose/base.yml"
expect "an empty compose file" "$r" 1 "compose/base.yml: no YAML document"

r="$(new_tree compose-list)"
printf -- '- services\n' > "$r/compose/base.yml"
expect "a compose file that is not a mapping" "$r" 1 \
  "compose/base.yml:1: the document is not a mapping"

r="$(new_tree compose-services-list)"
printf 'services:\n  - example\n' > "$r/compose/base.yml"
expect "services that are not a mapping" "$r" 1 \
  "compose/base.yml:2: services is not a mapping"

r="$(new_tree compose-service-scalar)"
printf 'services:\n  example: "8080:8080"\n' > "$r/compose/base.yml"
expect "a service that is not a mapping" "$r" 1 \
  "compose/base.yml:2: services.example is not a mapping"

r="$(new_tree helm-empty-render)"
for t in "$r"/deployment/helm/aura/templates/*.yaml; do : > "$t"; done
expect "a chart that renders nothing" "$r" 1 "renders no manifest"

# A render larger than a pipe buffer: a reader that stops at its first
# match must not turn a valid render into a failure.
r="$(new_tree helm-large-render)"
{
  printf 'apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: big\n'
  awk 'BEGIN { for (i = 0; i < 100000; i++) print "# padding" }'
} > "$r/deployment/helm/aura/templates/big.yaml"
expect "a render larger than a pipe buffer" "$r" 0 "ok: helm: 1 charts"

# The dashboard root is a node too: the check and the rules walk the same
# nodes, so an expr on the root is checked.
r="$(new_tree dashboard-root-expr)"
printf '{"expr": 12, "targets": [{"expr": "up"}]}\n' \
  > "$r/deployment/grafana/aura-overview.json"
expect "a numeric expr on the dashboard root" "$r" 1 \
  "is not a non-empty string"

printf '%d passed, %d failed\n' "${passed}" "${failed}"
[ "${failed}" = 0 ]
