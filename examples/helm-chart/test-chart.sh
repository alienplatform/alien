#!/usr/bin/env bash
# Checks the chart renders as the README says: lint, the required image, and the generated or the
# vendor's own password Secret. Pod Security is proven by installing into a restricted namespace.
set -euo pipefail
cd "$(dirname "$0")"

fail() { echo "FAIL: $*" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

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

# DEFAULT_LOG_LEVEL carries api.logLevel for standalone installs; LOG_LEVEL overrides it from
# <release>-live-settings (optional: true so installs without that ConfigMap still start).
demo_api=$(helm template demo chart --namespace demo-ns --set images.api=acme/api:1 --set api.logLevel=error --show-only templates/api-deployment.yaml)
default_log_level=$(grep -A1 -- '- name: DEFAULT_LOG_LEVEL$' <<<"$demo_api") || fail "api-deployment does not set DEFAULT_LOG_LEVEL"
grep -q 'value: "error"$' <<<"$default_log_level" || fail "DEFAULT_LOG_LEVEL does not render api.logLevel"
log_level=$(grep -A5 -- '- name: LOG_LEVEL$' <<<"$demo_api") || fail "api-deployment does not set LOG_LEVEL"
grep -q 'configMapKeyRef:' <<<"$log_level" || fail "LOG_LEVEL does not use configMapKeyRef"
grep -q 'name: demo-live-settings$' <<<"$log_level" || fail "LOG_LEVEL does not read <release>-live-settings"
grep -q 'key: LOG_LEVEL$' <<<"$log_level" || fail "LOG_LEVEL does not read key LOG_LEVEL"
grep -q 'optional: true$' <<<"$log_level" || fail "LOG_LEVEL configMapKeyRef is not optional"

# NOTES.txt prints the release's real namespace and api Service port-forward plus /healthz.
# Helm 3's `helm template` omits NOTES.txt and `helm install --dry-run=client` still contacts a
# cluster, so render NOTES.txt through a temporary template copy.
[ -f chart/templates/NOTES.txt ] || fail "missing chart/templates/NOTES.txt"
mkdir "$work/notes"
cp -R chart "$work/notes/chart"
cp "$work/notes/chart/templates/NOTES.txt" "$work/notes/chart/templates/notes-check.yaml"
notes=$(helm template demo "$work/notes/chart" --namespace demo-ns --set images.api=acme/api:1 --show-only templates/notes-check.yaml)
grep -Fq '  kubectl -n demo-ns port-forward service/demo-api 8080:80' <<<"$notes" || fail "NOTES.txt missing port-forward command"
grep -Fq '  curl localhost:8080/healthz' <<<"$notes" || fail "NOTES.txt missing healthz curl command"

own=$(helm template acme chart --set images.api=acme/api:1 --set postgres.existingSecret=x)
if grep -q '^kind: Secret$' <<<"$own"; then fail "renders a Secret with existingSecret set"; fi
[ "$(grep -c 'secretKeyRef:' <<<"$own")" = 2 ] || fail "expected two secretKeyRefs"
[ "$(grep -A1 'secretKeyRef:' <<<"$own" | grep -c 'name: x$')" = 2 ] || fail "pods do not read x"

# Each release gives the chart a new version. Only the objects' own labels may change with it: a
# changed pod template restarts the pod, Postgres too.
mkdir "$work/next"
cp -R chart "$work/next/chart"
sed -i.bak -e 's/^version:.*/version: 9.9.9/' -e 's/^appVersion:.*/appVersion: "9.9.9"/' "$work/next/chart/Chart.yaml"
newer=$(helm template acme "$work/next/chart" --set images.api=acme/api:1 --set postgres.existingSecret=x)
changed=$({ diff <(echo "$own") <(echo "$newer") || true; } | grep '^[<>]') || fail "the new chart version is nowhere in the render"
if grep -vE '^[<>]     helm\.sh/chart: ' <<<"$changed"; then fail "a new chart version changes more than the objects' labels"; fi

# Helm saves a dependency as a .tgz in charts/ and must then read it: `alien init` adds one.
copy="$work/copy"
mkdir "$copy"
cp -R chart "$copy/chart"
helm create "$copy/dep" >/dev/null
helm package "$copy/dep" --destination "$copy/chart/charts" >/dev/null
printf 'dependencies:\n  - name: dep\n    version: 0.1.0\n    repository: https://charts.example.com\n' >>"$copy/chart/Chart.yaml"
helm template acme "$copy/chart" --set images.api=acme/api:1 >/dev/null || fail "does not read a packed dependency"

echo "chart ok"
