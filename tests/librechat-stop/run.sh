#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
export COMPOSE_PROJECT_NAME="stop$(openssl rand -hex 6)"
export CLIENT_IMAGE=$(awk '/^  librechat:/{client=1;next} client && /image:/{print $2;exit}' ../../docker-compose.yml)
[[ "$CLIENT_IMAGE" = ghcr.io/danny-avila/librechat:* ]] || exit 2
export TEST_KEY=$(openssl rand -hex 32) TEST_IV=$(openssl rand -hex 16)
export TEST_JWT=$(openssl rand -hex 32) TEST_REFRESH=$(openssl rand -hex 32)
cleanup() { docker compose down --volumes --timeout 5; }
trap cleanup EXIT
docker compose up -d
export TEST_URL="http://$(docker compose port librechat 3080)"
[[ "$TEST_URL" =~ ^http://127\.0\.0\.1:[0-9]+$ ]] || exit 2
curl --retry 45 --retry-delay 2 --retry-all-errors -fsS "$TEST_URL/health" >/dev/null
streamtrust verify --adapter ./adapter.mjs --repetitions 3 --output "${REPORT_DIR:-${TMPDIR:-/tmp}/$COMPOSE_PROJECT_NAME}"
