#!/usr/bin/env bash
#
# Path-addressed OpenStack sites: `http(s)://base_domain/{instance|uuid}_{port}/...`.
#
# Boots a hermetic config (no committed fixture needed), the Nova/Keystone mock
# and the HTTP upstream stub, then asserts over the HTTP and TLS listeners:
#
#   * `/web_18501/` forwards upstream as `/`,
#   * `/web_18501/api/v1?x=1` strips the prefix and preserves the query,
#   * UUID addressing works (`/{uuid}_{port}/...`),
#   * the wildcard host form is NOT routable for an `addressing: path` site,
#   * malformed prefixes and a port denied by the firewall return 404/403,
#   * HTTPS terminates on the exact base domain (no wildcard certificate needed).
#
# Re-run from the repository root:
#     scripts/e2e/13-path-addressing.sh
#
# Ports are fixed and hermetic (everything lives under target/e2e-p13):
#   upstream 18501 · control-plane mock 18503 · HTTP 18511 · TLS 18512
#   metrics 18513.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

UP=18501
OS_PORT=18503
HTTP_PORT=18511
TLS_PORT=18512
METRICS_PORT=18513

UUID="33333333-3333-3333-3333-333333333333"
BASE="path.test"

WORK="target/e2e-p13"
CFG_DIR="$WORK/config"
SITES_DIR="$CFG_DIR/sites"
ENVS_DIR="$CFG_DIR/openstack"
FW_DIR="$WORK/firewall"
SERVERS_DIR="$WORK/servers"
LOG_DIR="$WORK/logs"
PIDFILE="$WORK/iris.pid"
RECORD="$WORK/os-record.jsonl"

rm -rf "$WORK"
mkdir -p "$SITES_DIR" "$ENVS_DIR" "$FW_DIR" "$SERVERS_DIR" "$LOG_DIR"

echo "[build] cargo build --bin iris"
cargo build --bin iris --quiet
TARGET_DIR="$(cargo metadata --format-version 1 --no-deps 2>/dev/null \
  | python3 -c 'import sys,json;print(json.load(sys.stdin)["target_directory"])')"
IRIS_BIN="$TARGET_DIR/debug/iris"
echo "[build] binary: $IRIS_BIN"

STUB_PID=""
OS_PID=""
IRIS_PID=""

cleanup() {
  if [ -n "$IRIS_PID" ]; then kill "$IRIS_PID" 2>/dev/null || true; fi
  if [ -n "$OS_PID" ]; then kill "$OS_PID" 2>/dev/null || true; fi
  if [ -n "$STUB_PID" ]; then kill "$STUB_PID" 2>/dev/null || true; fi
}
trap cleanup EXIT

# --- hermetic fixtures ------------------------------------------------------

cat > "$ENVS_DIR/prod.yaml" <<YAML
timeout_secs: 5
cache_ttl_secs: 86400
auth:
  api_url: http://127.0.0.1:$OS_PORT/v3
  approach: application_credential
  application_credential_id: e2e-id
  application_credential_secret: e2e-secret
nova: {}
YAML

cat > "$SITES_DIR/001-path.yaml" <<YAML
name: rent-path
mode: openstack
base_domain: $BASE
addressing: path
http: true
https: true
cert_file: tests/fixtures/certs/path.test.crt
key_file: tests/fixtures/certs/path.test.key
firewall_dir: $FW_DIR
openstack_env: prod
YAML

# `web` and the UUID resolve to the same loopback upstream; only the allowed
# target port is authorized by the firewall. `missing` has a role (ACL passes)
# but no Nova fixture, so discovery must return 404.
for role in web "$UUID" missing; do
  cat > "$FW_DIR/$role.role" <<YAML
allowed_ports:
  - $UP
YAML
done

cat > "$SERVERS_DIR/web.json" <<JSON
{
  "servers": [
    {
      "id": "$UUID",
      "name": "web",
      "addresses": {
        "net-a": [
          { "version": 4, "addr": "127.0.0.1", "OS-EXT-IPS:type": "floating" }
        ]
      }
    }
  ]
}
JSON

cat > "$SERVERS_DIR/$UUID.json" <<JSON
{
  "server": {
    "id": "$UUID",
    "name": "web",
    "addresses": {
      "net-a": [
        { "version": 4, "addr": "127.0.0.1", "OS-EXT-IPS:type": "floating" }
      ]
    }
  }
}
JSON

# --- helpers ----------------------------------------------------------------

response_headers() { # $1=path [$2=extra curl args...]
  local path="$1"
  shift
  curl -sS -D - -o /dev/null --max-time 10 -H "Host: $BASE" "$@" \
    "http://127.0.0.1:$HTTP_PORT$path" 2>/dev/null || true
}

status_for() { # $1=path
  curl -s -o /dev/null -w '%{http_code}' --max-time 10 -H "Host: $BASE" \
    "http://127.0.0.1:$HTTP_PORT$1" 2>/dev/null || true
}

header_value() { # $1=header name, rest=raw response headers on stdin
  local name="$1"
  tr -d '\r' | awk -v want="$name" 'tolower($1)==want":"{print $2; exit}'
}

assert_upstream_path() { # $1=request path, $2=expected upstream target
  local req_path="$1" expected="$2" hdrs actual
  hdrs="$(response_headers "$req_path")"
  actual="$(printf '%s\n' "$hdrs" | header_value "x-upstream-path")"
  printf '    %-54s %s\n' "$req_path -> upstream" "${actual:-<none>}"
  if [ "$actual" != "$expected" ]; then
    echo "ASSERT FAIL: $req_path expected upstream '$expected', got '${actual:-<none>}'"
    exit 1
  fi
}

assert_status() { # $1=request path, $2=expected status
  local code
  code="$(status_for "$1")"
  printf '    %-54s HTTP %s\n' "$1" "$code"
  if [ "$code" != "$2" ]; then
    echo "ASSERT FAIL: $1 expected HTTP $2, got $code"
    exit 1
  fi
}

# --- start control plane, upstream and iris --------------------------------

echo "[mock] control plane on 127.0.0.1:$OS_PORT (servers=$SERVERS_DIR)"
python3 scripts/mock_openstack.py \
  --port "$OS_PORT" --servers-dir "$SERVERS_DIR" --record "$RECORD" \
  > "$LOG_DIR/mock.log" 2>&1 &
OS_PID=$!
for _ in $(seq 1 50); do
  if curl -s -o /dev/null --max-time 1 \
    "http://127.0.0.1:$OS_PORT/v2.1/servers?name=__probe__" 2>/dev/null; then
    break
  fi
  sleep 0.1
done

echo "[stub] upstream on $UP"
python3 tests/stubs/upstream.py --port "$UP" > "$LOG_DIR/stub-$UP.log" 2>&1 &
STUB_PID=$!

echo "[iris] http=127.0.0.1:$HTTP_PORT https=127.0.0.1:$TLS_PORT"
IRIS_HTTP_LISTEN_ADDR="127.0.0.1:$HTTP_PORT" \
  IRIS_HTTP_LISTEN_TLS_ADDR="127.0.0.1:$TLS_PORT" \
  "$IRIS_BIN" run --config-dir "$CFG_DIR" --pidfile "$PIDFILE" \
  --metrics-listen "127.0.0.1:$METRICS_PORT" > "$LOG_DIR/iris.log" 2>&1 &
IRIS_PID=$!

ready=0
for _ in $(seq 1 60); do
  if [ "$(status_for "/web_${UP}/")" = "200" ]; then
    ready=1
    break
  fi
  sleep 0.2
done
if [ "$ready" != "1" ]; then
  echo "FAIL: iris did not become ready; log follows"
  cat "$LOG_DIR/iris.log"
  exit 1
fi

# --- phase 1: prefix stripping and query preservation -----------------------

echo
echo "=== phase 1: path prefix stripping (name + UUID) ==="
assert_upstream_path "/web_${UP}/" "/"
assert_upstream_path "/web_${UP}" "/"
assert_upstream_path "/web_${UP}/api/v1" "/api/v1"
assert_upstream_path "/web_${UP}/api/v1?x=1&y=two" "/api/v1?x=1&y=two"
assert_upstream_path "/${UUID}_${UP}/api" "/api"

# --- phase 2: invalid addressing and firewall ------------------------------

echo
echo "=== phase 2: invalid prefixes / firewall ==="
assert_status "/" "404"
assert_status "/web/" "404"
assert_status "/web_0/" "404"
assert_status "/web_65536/" "404"
assert_status "/web_${UP}abc/" "404"
# The host form belongs to `addressing: subdomain` sites only.
code="$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 \
  -H "Host: web-${UP}.${BASE}" "http://127.0.0.1:$HTTP_PORT/" 2>/dev/null || true)"
printf '    %-54s HTTP %s\n' "wildcard host on a path site" "$code"
if [ "$code" != "404" ]; then
  echo "ASSERT FAIL: wildcard host must not route on an addressing:path site, got $code"
  exit 1
fi
assert_status "/web_17999/" "403"
assert_status "/missing_${UP}/" "404"

# --- phase 3: HTTPS on the exact base domain --------------------------------

echo
echo "=== phase 3: HTTPS exact-base certificate + path rewrite ==="
chain_count="$(openssl s_client -connect "127.0.0.1:${TLS_PORT}" -servername "$BASE" \
  -showcerts </dev/null 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)"
printf '    %-54s %s certificate(s)\n' "TLS chain for $BASE" "$chain_count"
if [ "$chain_count" -lt 2 ]; then
  echo "ASSERT FAIL: TLS handshake must serve leaf + intermediate, got $chain_count certificate(s)"
  exit 1
fi

hdrs="$(curl -sS -D - -o /dev/null --max-time 20 \
  --cacert tests/fixtures/certs/path.test.root.crt \
  --connect-to "${BASE}:443:127.0.0.1:${TLS_PORT}" \
  "https://${BASE}/web_${UP}/api?tls=1" 2>/dev/null || true)"
code="$(printf '%s\n' "$hdrs" | tr -d '\r' | awk 'NR==1{print $2}')"
actual="$(printf '%s\n' "$hdrs" | header_value "x-upstream-path")"
printf '    %-54s HTTP %s upstream %s\n' "HTTPS /web_${UP}/api?tls=1" "$code" "${actual:-<none>}"
if [ "$code" != "200" ] || [ "$actual" != "/api?tls=1" ]; then
  echo "ASSERT FAIL: HTTPS path addressing expected 200 + /api?tls=1"
  exit 1
fi

echo
echo "ALL P19 PATH-ADDRESSING E2E ASSERTIONS PASSED"
