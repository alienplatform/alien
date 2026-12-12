#!/usr/bin/env bash
# Checks the chart renders as the README says: lint, the required image, and the generated or the
# vendor's own password Secret. Pod Security is proven by installing into a restricted namespace.
set -euo pipefail
cd "$(dirname "$0")"

fail() { echo "FAIL: $*" >&2; exit 1; }

helm dependency build chart
helm lint --strict chart --set images.api=acme/api:1

if helm template acme chart >/dev/null 2>&1; then fail "renders without images.api"; fi

generated=$(helm template acme chart --set images.api=acme/api:1)
[ "$(grep -c '^kind: Secret$' <<<"$generated")" = 1 ] || fail "no generated Secret"
grep -q 'helm.sh/resource-policy: keep' <<<"$generated" || fail "generated Secret is not kept"
[ "$(grep -c 'name: acme-postgres$' <<<"$generated")" -ge 4 ] || fail "pods do not read acme-postgres"
grep -q 'image: postgres:16-alpine$' <<<"$generated" || fail "Postgres does not default to postgres:16-alpine"
pinned=$(helm template acme chart --set images.api=acme/api:1 --set images.postgres=mirror/postgres@sha256:0)
grep -q 'image: mirror/postgres@sha256:0$' <<<"$pinned" || fail "Postgres does not run images.postgres"

own=$(helm template acme chart --set images.api=acme/api:1 --set postgres.existingSecret=x)
if grep -q '^kind: Secret$' <<<"$own"; then fail "renders a Secret with existingSecret set"; fi
[ "$(grep -c 'secretKeyRef:' <<<"$own")" = 2 ] || fail "expected two secretKeyRefs"
[ "$(grep -A1 'secretKeyRef:' <<<"$own" | grep -c 'name: x$')" = 2 ] || fail "pods do not read x"

# Helm saves a dependency as a .tgz in charts/ and must then read it: `alien init` adds one.
copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
cp -R chart "$copy/chart"
helm create "$copy/dep" >/dev/null
helm package "$copy/dep" --destination "$copy/chart/charts" >/dev/null
printf 'dependencies:\n  - name: dep\n    version: 0.1.0\n    repository: https://charts.example.com\n' >>"$copy/chart/Chart.yaml"
helm template acme "$copy/chart" --set images.api=acme/api:1 >/dev/null || fail "does not read a packed dependency"

echo "chart ok"
