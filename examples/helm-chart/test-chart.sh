#!/usr/bin/env bash
# Checks the chart renders as the README says: lint, the required image, the generated or the
# vendor's own password Secret, and the restricted Pod Security settings on every pod.
set -euo pipefail
cd "$(dirname "$0")"

fail() { echo "FAIL: $*" >&2; exit 1; }

helm lint --strict chart --set images.api=acme/api:1

if helm template acme chart >/dev/null 2>&1; then fail "renders without images.api"; fi

generated=$(helm template acme chart --set images.api=acme/api:1)
[ "$(grep -c '^kind: Secret$' <<<"$generated")" = 1 ] || fail "no generated Secret"
grep -q 'helm.sh/resource-policy: keep' <<<"$generated" || fail "generated Secret is not kept"
[ "$(grep -c 'name: acme-postgres$' <<<"$generated")" -ge 4 ] || fail "pods do not read acme-postgres"

own=$(helm template acme chart --set images.api=acme/api:1 --set postgres.existingSecret=x)
if grep -q '^kind: Secret$' <<<"$own"; then fail "renders a Secret with existingSecret set"; fi
[ "$(grep -c 'secretKeyRef:' <<<"$own")" = 2 ] || fail "expected two secretKeyRefs"
[ "$(grep -A1 'secretKeyRef:' <<<"$own" | grep -c 'name: x$')" = 2 ] || fail "pods do not read x"

for field in 'runAsNonRoot: true' 'type: RuntimeDefault' 'allowPrivilegeEscalation: false' \
  'drop: \["ALL"\]'; do
  [ "$(grep -c "$field" <<<"$generated")" = 2 ] || fail "both pods need $field"
done

echo "chart ok"
