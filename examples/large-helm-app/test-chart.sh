#!/usr/bin/env bash
# Checks the chart renders as the README says (needs helm and src/'s dependencies): lint, then
# src/chart-check.ts renders it with each setting and checks every workload. Pod Security and the
# settings' effect are proven by installing into a restricted namespace.
set -euo pipefail
cd "$(dirname "$0")"

helm lint --strict chart --set images.registry=registry.example.com --set images.tag=1 \
  --set localModel.enabled=true
node --test src/chart-check.ts
