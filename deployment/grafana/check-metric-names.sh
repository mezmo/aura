#!/usr/bin/env bash
# Check that every metric name a Grafana dashboard queries is an instrument
# `aura::metrics` declares, under the Prometheus name it scrapes as.
#
#   deployment/grafana/check-metric-names.sh [dashboard.json ...]
#
# With no argument every dashboard in this directory is checked. The
# instrument catalogue is read from METRICS_SOURCE (default
# crates/aura/src/metrics.rs) and expanded to the series each instrument
# exports the way opentelemetry-prometheus names them: dots to underscores,
# `_seconds` for unit `s`, `_total` on a counter, `_bucket`, `_sum` and
# `_count` on a histogram, the bare name on a gauge or up-down counter. Panel
# expressions and template-variable queries are both read. Exit 1 lists the
# names a dashboard queries that no instrument exports.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
source=${METRICS_SOURCE:-$here/../../crates/aura/src/metrics.rs}
if (($# == 0)); then
  shopt -s nullglob
  set -- "$here"/*.json
  shopt -u nullglob
  if (($# == 0)); then
    echo "no dashboards in $here" >&2
    exit 1
  fi
fi

declared=$(awk '
  match($0, /\.(f64|u64|i64)_(histogram|counter|up_down_counter|gauge)\("[a-z0-9_.]+"\)/) {
    decl = substr($0, RSTART, RLENGTH)
    kind = decl; sub(/^\.(f64|u64|i64)_/, "", kind); sub(/\(.*/, "", kind)
    name = decl; sub(/^[^"]*"/, "", name); sub(/".*/, "", name)
    gsub(/\./, "_", name)
    pending = name; pending_kind = kind; next
  }
  pending != "" && /\.with_unit\("s"\)/ { pending = pending "_seconds" }
  pending != "" && /\.build\(\)/ {
    if (pending_kind == "counter") print pending "_total"
    else if (pending_kind == "histogram") {
      print pending "_bucket"; print pending "_sum"; print pending "_count"
    } else print pending
    pending = ""
  }
' "$source" | sort -u)
instruments=$(grep -cE '\.(f64|u64|i64)_(histogram|counter|up_down_counter|gauge)\("' "$source" || true)

# Attribute keys the module declares, as Prometheus label names, plus the
# labels Prometheus itself adds. These are the identifiers in an expression
# that look like metric names but are not.
labels=$(awk '
  match($0, /const [A-Z_]+: &str = "[a-z0-9_.]+"/) {
    name = substr($0, RSTART, RLENGTH); sub(/^[^"]*"/, "", name); sub(/".*/, "", name)
    gsub(/\./, "_", name); print name
  }
' "$source"; printf 'le\ninstance\njob\n')

# Every query in a dashboard: panel expressions and the template variables'
# queries, which Grafana stores as a string or as an object with a `query`.
queries() {
  jq -r '
    (.. | objects | select(has("expr")) | .expr),
    (.templating.list[]? | .query | if type == "object" then .query else . end),
    (.templating.list[]? | .definition // empty)
  ' "$1"
}

# Every metric-shaped identifier in every query, minus the label names.
names() {
  queries "$1" | { grep -oE '\b(aura|gen_ai|mcp|http)_[a-z0-9_]+' || true; } | sort -u \
    | comm -23 - <(printf '%s\n' "$labels" | sort -u)
}

status=0
for dashboard in "$@"; do
  missing=$(names "$dashboard" | comm -23 - <(printf '%s\n' "$declared"))
  if [[ -n $missing ]]; then
    echo "series queried by $dashboard that no instrument in $source exports:" >&2
    printf '  %s\n' $missing >&2
    status=1
    continue
  fi
  queried=$(names "$dashboard" | wc -l)
  echo "ok: $queried series queried by $dashboard, all exported by the $instruments instruments in $source"
done
exit $status
