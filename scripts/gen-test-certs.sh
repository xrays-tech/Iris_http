#!/usr/bin/env bash
#
# Regenerate the TLS test certificates used by P4 unit tests, `scripts/e2e/04-tls.sh`
# and `scripts/e2e/13-path-addressing.sh`.
#
# The generated PEM files are committed so tests are reproducible without a
# build-time dependency on the `openssl` CLI; run this script only when the
# fixtures must change.
#
# File names are fixed because tests/site fixtures reference them:
#   www.example.com.crt/.key  -> forward site `www.example.com`
#   rent.do.top.crt/.key      -> openstack wildcard `*.rent.do.top`
#   path.test.crt/.key        -> leaf + intermediate fullchain for `path.test`
#   path.test.root.crt        -> test root CA used by curl `--cacert`
#
# Requires an OpenSSL CLI that supports `-addext` (OpenSSL 1.1.1+).
#
# Re-run from the repository root:
#     scripts/gen-test-certs.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="$ROOT/tests/fixtures/certs"
DAYS=3650

mkdir -p "$OUT"

# gen <file-stem> <CN> <subjectAltName>
gen() {
  local stem="$1" cn="$2" san="$3"
  openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days "$DAYS" \
    -keyout "$OUT/$stem.key" -out "$OUT/$stem.crt" \
    -subj "/CN=$cn" -addext "subjectAltName=$san"
  echo "[cert] wrote $OUT/$stem.crt ($cn; SAN=$san)"
}

# gen_fullchain <file-stem> <CN> <subjectAltName>
#
# Produces a test root CA, an intermediate CA and a leaf certificate. The
# committed leaf bundle contains only leaf + intermediate (the normal nginx
# `fullchain.pem` shape); the root is kept separately for client trust.
# Root/intermediate private keys stay in a temporary directory and are not
# committed.
gen_fullchain() {
  local stem="$1" cn="$2" san="$3"
  local tmp
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN

  openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days "$DAYS" \
    -keyout "$tmp/root.key" -out "$tmp/root.crt" \
    -subj "/CN=Iris Test Root CA" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign"

  openssl req -newkey rsa:2048 -nodes -sha256 \
    -keyout "$tmp/intermediate.key" -out "$tmp/intermediate.csr" \
    -subj "/CN=Iris Test Intermediate CA"
  cat > "$tmp/intermediate.ext" <<'EOF'
basicConstraints=critical,CA:TRUE,pathlen:0
keyUsage=critical,keyCertSign,cRLSign
subjectKeyIdentifier=hash
authorityKeyIdentifier=keyid,issuer
EOF
  openssl x509 -req -in "$tmp/intermediate.csr" \
    -CA "$tmp/root.crt" -CAkey "$tmp/root.key" -CAcreateserial \
    -out "$tmp/intermediate.crt" -days "$DAYS" -sha256 \
    -extfile "$tmp/intermediate.ext"

  openssl req -newkey rsa:2048 -nodes -sha256 \
    -keyout "$OUT/$stem.key" -out "$tmp/leaf.csr" -subj "/CN=$cn"
  cat > "$tmp/leaf.ext" <<EOF
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=$san
subjectKeyIdentifier=hash
authorityKeyIdentifier=keyid,issuer
EOF
  openssl x509 -req -in "$tmp/leaf.csr" \
    -CA "$tmp/intermediate.crt" -CAkey "$tmp/intermediate.key" -CAcreateserial \
    -out "$tmp/leaf.crt" -days "$DAYS" -sha256 \
    -extfile "$tmp/leaf.ext"

  cat "$tmp/leaf.crt" "$tmp/intermediate.crt" > "$OUT/$stem.crt"
  cp "$tmp/root.crt" "$OUT/$stem.root.crt"
  rm -rf "$tmp"
  trap - RETURN
  echo "[cert] wrote $OUT/$stem.crt (leaf + intermediate; $cn; SAN=$san)"
  echo "[cert] wrote $OUT/$stem.root.crt (test root CA)"
}

gen www.example.com www.example.com "DNS:www.example.com"
gen rent.do.top      rent.do.top      "DNS:*.rent.do.top,DNS:rent.do.top"
gen_fullchain path.test path.test "DNS:path.test"

echo "done: regenerated test certificates in $OUT"
