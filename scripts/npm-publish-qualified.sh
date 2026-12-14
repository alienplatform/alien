#!/usr/bin/env bash
# Publish already-built npm tarballs, in the order given, without rebuilding them.
#
# Usage: npm-publish-qualified.sh [--dry-run] [--require-trusted-publishing] [--tag TAG] (TARBALL... | --dir DIR)
#
# --dir DIR publishes every tarball in DIR in the dev channel's dependency order (native
# packages and leaf dependencies first, public entry points last) and fails when DIR holds a
# tarball that order does not name, so a newly packed package is never silently skipped.
#
# Runs in the protected `npm` publish jobs, which authenticate to npm with GitHub OIDC
# (trusted publishing). It never reads or sets an npm token. Each tarball must name a
# @alienplatform/* package and carry the version in EXPECTED_VERSION (an exact version), or one
# that matches EXPECTED_VERSION_PATTERN (an extended regex). A version already on the registry
# is skipped when its integrity matches the tarball and is an error when it does not, so a
# resumed run is safe.
set -euo pipefail

dry_run=false
require_tp=false
tag=""
dir=""
while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) dry_run=true; shift ;;
    --require-trusted-publishing) require_tp=true; shift ;;
    --tag) tag="${2:?--tag needs a value}"; shift 2 ;;
    --dir) dir="${2:?--dir needs a value}"; shift 2 ;;
    --) shift; break ;;
    -*) echo "::error::unknown option $1" >&2; exit 2 ;;
    *) break ;;
  esac
done
if [ -n "$dir" ]; then
  [ $# -eq 0 ] || { echo "::error::give tarballs or --dir, not both" >&2; exit 2; }
  [ -d "$dir" ] || { echo "::error::$dir is not a directory" >&2; exit 2; }
  ordered=()
  for pattern in \
    '*bindings-darwin-arm64*' '*bindings-darwin-x64*' \
    '*bindings-linux-x64-gnu*' '*bindings-linux-arm64-gnu*' \
    '*ai-gateway-darwin-arm64*' '*ai-gateway-darwin-x64*' \
    '*ai-gateway-linux-x64-gnu*' '*ai-gateway-linux-x64-musl*' \
    '*ai-gateway-linux-arm64-gnu*' '*ai-gateway-linux-arm64-musl*' \
    '*core*' '*ai-gateway-[0-9]*' '*bindings-[0-9]*' '*commands*' '*sdk*' '*testing*' \
    '*platform-api*' '*manager-api*'; do
    mapfile -t matches < <(compgen -G "$dir/${pattern}.tgz" || true)
    [ "${#matches[@]}" -gt 0 ] || continue
    ordered+=("${matches[@]}")
  done
  missing="$(comm -23 \
    <(cd "$dir" && ls -- *.tgz | sort) \
    <(printf '%s\n' ${ordered[@]+"${ordered[@]}"} | xargs -n1 basename | sort -u))"
  if [ -n "$missing" ]; then
    echo "::error::packed but never published: $(tr '\n' ' ' <<< "$missing")" >&2
    exit 1
  fi
  set -- ${ordered[@]+"${ordered[@]}"}
fi
[ $# -gt 0 ] || { echo "::error::no tarballs given" >&2; exit 2; }
if [ -z "${EXPECTED_VERSION:-}" ] && [ -z "${EXPECTED_VERSION_PATTERN:-}" ]; then
  echo "::error::set EXPECTED_VERSION or EXPECTED_VERSION_PATTERN" >&2
  exit 2
fi

node_version="$(node --version)"
npm_version="$(npm --version)"
echo "node $node_version, npm $npm_version"
if [ "$require_tp" = true ]; then
  # npm trusted publishing (OIDC) needs Node >= 22.14 and npm >= 11.5.1.
  if ! node -e '
    const [nodeMajor, nodeMinor] = process.versions.node.split(".").map(Number)
    const [npmMajor, npmMinor, npmPatch] = process.argv[1].split(".").map(Number)
    const nodeOk = nodeMajor > 22 || (nodeMajor === 22 && nodeMinor >= 14)
    const npmOk = npmMajor > 11 || (npmMajor === 11 && (npmMinor > 5 || (npmMinor === 5 && npmPatch >= 1)))
    process.exit(nodeOk && npmOk ? 0 : 1)
  ' "$npm_version"; then
    echo "::error::trusted publishing needs Node >= 22.14 and npm >= 11.5.1 (have node $node_version, npm $npm_version)" >&2
    exit 1
  fi
fi

publish_tarball() {
  local tarball manifest name version local_integrity remote remote_status
  tarball="$(realpath "$1")"
  [ -f "$tarball" ] || { echo "::error::missing tarball $1" >&2; return 1; }
  manifest="$(tar -xOzf "$tarball" package/package.json)"
  name="$(jq -er '.name' <<< "$manifest")"
  version="$(jq -er '.version' <<< "$manifest")"
  case "$name" in
    @alienplatform/*) ;;
    *) echo "::error::refusing to publish $name from $1: not an @alienplatform package" >&2; return 1 ;;
  esac
  if [ -n "${EXPECTED_VERSION:-}" ]; then
    [ "$version" = "$EXPECTED_VERSION" ] || {
      echo "::error::$name has version $version in $1, expected $EXPECTED_VERSION" >&2
      return 1
    }
  else
    [[ "$version" =~ $EXPECTED_VERSION_PATTERN ]] || {
      echo "::error::$name has version $version in $1, which does not match $EXPECTED_VERSION_PATTERN" >&2
      return 1
    }
  fi

  local_integrity="sha512-$(openssl dgst -sha512 -binary "$tarball" | openssl base64 -A)"
  # Only a registry "not found" means unpublished; any other failure must stop the run.
  if remote="$(npm view "$name@$version" dist.integrity 2>&1)"; then
    remote_status=found
  elif grep -q 'E404' <<< "$remote"; then
    remote_status=missing
  else
    echo "::error::could not read $name@$version from the registry: $remote" >&2
    return 1
  fi

  if [ "$remote_status" = found ] && [ -n "$remote" ]; then
    [ "$remote" = "$local_integrity" ] || {
      echo "::error::$name@$version exists with different contents" >&2
      return 1
    }
    echo "$name@$version already matches the qualified package"
    return 0
  fi

  local args=(publish "$tarball" --access public)
  [ -z "$tag" ] || args+=(--tag "$tag")
  [ "$dry_run" = false ] || args+=(--dry-run)
  echo "npm ${args[*]}"
  npm "${args[@]}"
}

for tarball in "$@"; do
  publish_tarball "$tarball"
done
