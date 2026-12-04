#!/usr/bin/env bash
# The gate CI runs and agents run before saying a change is done.
# Usage: scripts/check.sh [--no-test]
set -uo pipefail
cd "$(dirname "$0")/.."

run_tests=true
for arg in "$@"; do
  case "$arg" in
    --no-test) run_tests=false ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

failed=()
log=$(mktemp)
trap 'rm -f "$log"' EXIT

step() {
  local name=$1
  shift
  local start=$SECONDS
  if "$@" >"$log" 2>&1; then
    printf 'PASS  %-12s %3ss\n' "$name" "$((SECONDS - start))"
  else
    printf 'FAIL  %-12s %3ss\n' "$name" "$((SECONDS - start))"
    tail -n 30 "$log" | sed 's/^/      /'
    failed+=("$name")
  fi
}

layering() {
  local deps bad=0
  deps=$(cargo metadata --no-deps --format-version 1 | jq -r '
    .packages[] | .name as $crate
    | .dependencies[] | select(.path != null or (.name | test("^gpui"))) | "\($crate) \(.name)"')
  while read -r crate dep; do
    case "$crate:$dep" in
      snak-teams:snak-chat | snak-demo:snak-chat | snak-mcp:snak-chat | snak-mcp:snak-teams) ;;
      snak-app:*) ;;
      *) echo "$crate must not depend on $dep"; bad=1 ;;
    esac
  done <<<"$deps"
  local leaks
  leaks=$(grep -rlE 'snak_(teams|demo|mcp)::' crates/snak-app/src | grep -v '^crates/snak-app/src/main\.rs$')
  if [ -n "$leaks" ]; then
    echo "only crates/snak-app/src/main.rs may name a backend crate; also found in:"
    echo "$leaks"
    bad=1
  fi
  return "$bad"
}

changeset() {
  local base
  base=$(git merge-base HEAD origin/main 2>/dev/null) || { echo "no origin/main to compare with"; return 0; }
  [ "$(git rev-parse HEAD)" = "$base" ] && return 0
  if git diff --name-only --diff-filter=A "$base" -- .changeset | grep -q '\.md$'; then
    return 0
  fi
  if git status --porcelain -- .changeset | grep -q '^?? .*\.md$'; then
    echo "a changeset exists but isn't committed yet"
    return 0
  fi
  echo "no changeset since $(git rev-parse --short "$base"): run changesetter add (--no-bump for CI, tooling and docs)"
  return 1
}

step fmt cargo fmt --all -- --check
step clippy cargo clippy --workspace --all-targets -- -D warnings
$run_tests && step test cargo test --workspace
step layering layering
step changeset changeset
command -v changesetter >/dev/null && step changesets changesetter status

if [ ${#failed[@]} -gt 0 ]; then
  echo "failed: ${failed[*]}"
  exit 1
fi
echo "all checks passed"
