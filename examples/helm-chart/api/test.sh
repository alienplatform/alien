#!/usr/bin/env bash
# Runs the api's tests against a real Postgres in Docker.
set -euo pipefail
cd "$(dirname "$0")"

container=$(docker run -d --rm -e POSTGRES_PASSWORD=test -p 127.0.0.1::5432 postgres:16-alpine)
trap 'docker rm -f "$container" >/dev/null' EXIT
port=$(docker port "$container" 5432/tcp | head -n1 | cut -d: -f2)

for _ in $(seq 1 60); do
  if docker exec "$container" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1; then break; fi
  sleep 0.5
done
docker exec "$container" pg_isready -U postgres -h 127.0.0.1 >/dev/null

TEST_DATABASE_URL="postgres://postgres:test@127.0.0.1:${port}/postgres" node --test server.test.ts
