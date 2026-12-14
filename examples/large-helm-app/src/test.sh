#!/usr/bin/env bash
# Runs the services' tests against real Postgres with pgvector, RabbitMQ, Valkey and Dex in Docker.
# The model is a small OpenAI-compatible stub inside the tests.
set -euo pipefail
cd "$(dirname "$0")"

node <<'JS'
const { packages } = require("./package-lock.json")
for (const [path, pkg] of Object.entries(packages)) {
  if (!pkg.dev && (pkg.hasInstallScript || pkg.os || pkg.cpu)) {
    throw new Error(`${path} has an install script or platform constraints. Install dependencies on the target platform.`)
  }
}
JS

# The same images the chart pins.
PGVECTOR=pgvector/pgvector:pg16@sha256:e6d8e5e37ceb25639628e11ca011b90ff6f2b7beb9c2698b2575f3b0038a4c30
RABBITMQ=rabbitmq:4-alpine@sha256:c71e1fed771e837b535e8dc6f54f09b6048190b71e85003d02afc07e6542f0df
VALKEY=valkey/valkey:8-alpine@sha256:bed06242130285d540e3ab29a3a4128b72a05aeef0753d89320d5c1bd9a3998f
DEX=ghcr.io/dexidp/dex:v2.46.0@sha256:933fcd3f523338c847b88ef84a7145fb2fcb7b9917f08418612afeaaa2001777

containers=()
work=$(mktemp -d)
cleanup() {
  if [ ${#containers[@]} -gt 0 ]; then docker rm -f "${containers[@]}" >/dev/null; fi
  rm -rf "$work"
}
trap cleanup EXIT

free_port() { node -e 'const s=require("net").createServer().listen(0,()=>{console.log(s.address().port);s.close()})'; }
published() { docker port "$1" "$2/tcp" | head -n1 | cut -d: -f2; }
wait_for() {
  local name=$1; shift
  for _ in $(seq 1 120); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 0.5
  done
  echo "$name did not start" >&2
  "$@"
}

postgres=$(docker run -d --rm -e POSTGRES_PASSWORD=test -p 127.0.0.1::5432 "$PGVECTOR")
containers+=("$postgres")
# A fixed port: a test restarts RabbitMQ, and the restarted container must listen where it did.
rabbitmq_port=$(free_port)
rabbitmq=$(docker run -d -e RABBITMQ_DEFAULT_USER=acme -e RABBITMQ_DEFAULT_PASS=rabbit-test \
  -p "127.0.0.1:${rabbitmq_port}:5672" "$RABBITMQ")
containers+=("$rabbitmq")
valkey=$(docker run -d --rm -p 127.0.0.1::6379 "$VALKEY" valkey-server --requirepass valkey-test)
containers+=("$valkey")

# Dex's issuer is the web's own address plus /dex, as in the chart, so the web's port is fixed here.
web_port=$(free_port)
# bcrypt of "test-password", the test user's password.
cat > "$work/dex.yaml" <<YAML
issuer: http://127.0.0.1:${web_port}/dex
storage:
  type: memory
web:
  http: 0.0.0.0:5556
oauth2:
  skipApprovalScreen: true
enablePasswordDB: true
staticPasswords:
  - email: test@acme.example
    username: test
    userID: 6a1a2b4e-6a4a-4c38-9f6e-1f4a0d7b9c11
    hashFromEnv: TEST_USER_HASH
staticClients:
  - id: acme-web
    name: Acme
    secretEnv: OIDC_CLIENT_SECRET
    redirectURIs: ["http://127.0.0.1:${web_port}/callback"]
YAML
chmod 644 "$work/dex.yaml"
dex=$(docker run -d --rm -v "$work/dex.yaml:/etc/dex/config.yaml:ro" \
  -e 'TEST_USER_HASH=$2a$10$LZIt3sIqRlymA.SUyfld8eNMLEt8NrjTbr/5vF7Y5JqCGi.zYVXYO' \
  -e OIDC_CLIENT_SECRET=client-test -p 127.0.0.1::5556 "$DEX" dex serve /etc/dex/config.yaml)
containers+=("$dex")

wait_for postgres docker exec "$postgres" pg_isready -U postgres -h 127.0.0.1
wait_for rabbitmq docker exec "$rabbitmq" rabbitmq-diagnostics -q check_port_connectivity
wait_for valkey docker exec "$valkey" valkey-cli -a valkey-test --no-auth-warning ping
dex_port=$(published "$dex" 5556)
wait_for dex curl -sf "http://127.0.0.1:${dex_port}/dex/.well-known/openid-configuration"

TEST_POSTGRES="postgres://postgres:test@127.0.0.1:$(published "$postgres" 5432)/postgres" \
TEST_RABBITMQ_PORT=$rabbitmq_port \
TEST_RABBITMQ_CONTAINER=$rabbitmq \
TEST_VALKEY_PORT=$(published "$valkey" 6379) \
TEST_DEX_URL="http://127.0.0.1:${dex_port}" \
TEST_WEB_PORT=$web_port \
  node --test --test-concurrency=1 "$@" ./*.test.ts
