#!/usr/bin/env bash
# Lint the deployment configuration.
#
#   scripts/lint-deploy.sh
#
# Three checks, each over every file of its kind in the repository:
#   compose  every published port in docker-compose.yml and compose/ binds
#            127.0.0.1, and no compose file repeats a mapping key
#   helm     no chart values file, and no manifest the chart renders with
#            each values file or with every optional resource on, repeats
#            a mapping key (Helm keeps the last one without a word)
#   promql   every panel expression in deployment/grafana/*.json parses,
#            checked by promtool after Grafana's interval variables are
#            replaced with a duration
#
# ruby, helm and promtool run from PATH when there and otherwise from the
# pinned images below, which mount the repository at its own path.
# DEPLOY_LINT_ROOT points the checks at another tree (the tests use it).
# Exit 1 when any check finds something; each finding names its file.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "${DEPLOY_LINT_ROOT:-$here/..}" && pwd)
yaml_lint=$here/lib/yaml-lint.rb
# Paths below are relative to the root, so messages name repository paths.
cd "$root"

RUBY_IMAGE=ruby:3.4-slim
HELM_IMAGE=alpine/helm:3.19.0
PROMTOOL_IMAGE=prom/prometheus:v3.5.0

# Grafana's interval variables, replaced before parsing: an expression
# keeps any other variable, which parses only inside a quoted string.
GRAFANA_DURATION=5m

docker_run() {
  docker run --rm -i -e YAML_LINT_LABEL -v "$here:$here:ro" -v "$root:$root:ro" \
    -w "$root" "$@"
}

run_ruby() {
  if command -v ruby >/dev/null 2>&1; then
    ruby "$@"
  else
    docker_run "$RUBY_IMAGE" ruby "$@"
  fi
}

run_helm() {
  if command -v helm >/dev/null 2>&1; then
    helm "$@"
  else
    docker_run "$HELM_IMAGE" "$@"
  fi
}

run_promtool() {
  if command -v promtool >/dev/null 2>&1; then
    promtool "$@"
  else
    docker run --rm -i --entrypoint promtool "$PROMTOOL_IMAGE" "$@"
  fi
}

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# Every file under $1 named by the find predicates that follow, NUL-split
# into the array `found`. A missing directory yields no files.
collect() {
  local dir=$1
  shift
  found=()
  [[ -d $dir ]] || return 0
  local f
  while IFS= read -r -d '' f; do
    found+=("$f")
  done < <(find "$dir" -type f \( "$@" \) -print0 | sort -z)
}

check_compose() {
  local files=()
  [[ -f docker-compose.yml ]] && files+=("docker-compose.yml")
  collect compose -name '*.yml' -o -name '*.yaml'
  files+=(${found[@]+"${found[@]}"})
  if ((${#files[@]} == 0)); then
    echo "ok: compose: no compose files"
    return
  fi
  if run_ruby "$yaml_lint" compose "${files[@]}"; then
    echo "ok: compose: ${#files[@]} files, every port on 127.0.0.1"
  else
    fail "compose: the lines above name each port or key"
  fi
}

# The values that switch on every optional resource the chart has, so a
# repeated key in any template renders.
ALL_ON=(
  --set autoscaling.enabled=true
  --set podDisruptionBudget.enabled=true
  --set metrics.port=9100
  --set metrics.serviceMonitor.enabled=true
  --set metrics.podAnnotations.enabled=true
  --set serviceAccount.create=true
  --set secrets.openaiApiKey=lint
  --set secrets.anthropicApiKey=lint
  --set secrets.mezmoApiKey=lint
  --set secrets.awsAccessKeyId=lint
  --set secrets.awsSecretAccessKey=lint
)

# Render chart $1 with the remaining arguments and check the manifests for
# repeated keys under the label $label.
check_render() {
  local chart=$1 label=$2 out
  shift 2
  if ! out=$(run_helm template lint "$chart" "$@"); then
    fail "helm: $label does not render"
    return
  fi
  # Output of only separators, comments and blank lines checks nothing.
  # A here-string, not a pipe: grep -q stops at its first match, and
  # under pipefail the writer's SIGPIPE would fail a large render.
  if ! grep -qvE '^(---.*|#.*|[[:space:]]*)$' <<< "$out"; then
    fail "helm: $label renders no manifest"
    return
  fi
  if ! YAML_LINT_LABEL=$label run_ruby "$yaml_lint" dup - <<< "$out"; then
    fail "helm: $label renders a repeated key"
  fi
}

check_helm() {
  local charts=() chart values renders=0 before=$failures
  collect deployment/helm -name Chart.yaml
  charts=(${found[@]+"${found[@]}"})
  if ((${#charts[@]} == 0)); then
    echo "ok: helm: no charts"
    return
  fi
  for chart in "${charts[@]}"; do
    chart=$(dirname "$chart")
    collect "$chart" -name 'values*.yaml' -o -name 'values*.yml'
    if ((${#found[@]} > 0)) && ! run_ruby "$yaml_lint" dup "${found[@]}"; then
      fail "helm: the lines above name each repeated key in $chart"
    fi
    for values in ${found[@]+"${found[@]}"}; do
      check_render "$chart" "$values" -f "$values"
      renders=$((renders + 1))
    done
    check_render "$chart" "$chart (every optional resource on)" "${ALL_ON[@]}"
    renders=$((renders + 1))
  done
  if ((failures == before)); then
    echo "ok: helm: ${#charts[@]} charts, $renders renders"
  fi
}

# The nodes that hold a panel expression: every object with an expr key,
# the root included. The check and the rules file both walk these, so no
# node reaches one and not the other.
EXPR_NODES='def expr_nodes: .. | objects | select(has("expr"));'

# Each target of dashboard $1 whose expr is present but not a non-empty
# string, one line each: its path and the title of the innermost titled
# object holding it, the panel.
bad_exprs() {
  jq -r "$EXPR_NODES"'. as $d
    | path(expr_nodes) as $p
    | select(($d | getpath($p).expr) | type != "string" or . == "")
    | ([range(0; ($p | length) + 1) as $i | $p[:$i] as $q
        | ($d | getpath($q)) as $o
        | select(($o | type) == "object" and ($o | has("title")))
        | $q] | last) as $t
    | "\($p | map(tostring) | join(".")).expr in panel \(
        if $t then $d | getpath($t).title | tojson else "(untitled)" end)"
  ' "$1"
}

# A rules file with one recording rule per panel expression of dashboard
# $1, which promtool parses. jq writes each expression as a JSON string,
# which YAML reads as a double-quoted scalar.
dashboard_rules() {
  jq -r --arg d "$GRAFANA_DURATION" "$EXPR_NODES"'
    [expr_nodes | .expr | select(type == "string")]
    | to_entries
    | "groups:\n- name: dashboard\n  rules:",
      (.[] | "  - record: panel_expr_\(.key)\n    expr: \(
        .value
        | gsub("\\$(__(rate_interval|interval|range)\\b|\\{__(rate_interval|interval|range)\\})"; $d)
        | tojson)")
  ' "$1"
}

check_promql() {
  local dashboard rules err bad line checked=0 before=$failures
  collect deployment/grafana -name '*.json'
  if ((${#found[@]} == 0)); then
    echo "ok: promql: no dashboards"
    return
  fi
  for dashboard in "${found[@]}"; do
    # jq reads an empty file as no input and exits 0, so the file must
    # hold exactly one JSON value, an object.
    if ! jq -e -s 'length == 1 and (.[0] | type == "object")' \
      "$dashboard" >/dev/null 2>&1; then
      fail "promql: $dashboard is not one JSON object"
      continue
    fi
    if ! bad=$(bad_exprs "$dashboard"); then
      fail "promql: $dashboard is not a dashboard jq can read"
      continue
    fi
    if [[ -n $bad ]]; then
      while IFS= read -r line; do
        fail "promql: $dashboard: $line is not a non-empty string"
      done <<< "$bad"
    fi
    if ! rules=$(dashboard_rules "$dashboard"); then
      fail "promql: $dashboard is not a dashboard jq can read"
      continue
    fi
    if ! err=$(run_promtool check rules 2>&1 >/dev/null <<< "$rules"); then
      fail "promql: $dashboard has an expression promtool rejects" \
        "(panel_expr_N counts its expressions from 0):"
      printf '%s\n' "$err" >&2
    fi
    checked=$((checked + 1))
  done
  if ((failures == before)); then
    echo "ok: promql: $checked dashboards parse"
  fi
}

check_compose
check_helm
check_promql
exit $((failures > 0))
