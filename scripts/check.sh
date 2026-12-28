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
SKIPPED=99
log=$(mktemp)
trap 'rm -f "$log"' EXIT

step() {
  local name=$1
  shift
  local start=$SECONDS
  local rc=0
  "$@" >"$log" 2>&1 || rc=$?
  if [ "$rc" -eq 0 ]; then
    printf 'PASS  %-12s %3ss\n' "$name" "$((SECONDS - start))"
  elif [ "$rc" -eq "$SKIPPED" ]; then
    printf 'SKIP  %-12s %s\n' "$name" "$(tail -n 1 "$log")"
  else
    printf 'FAIL  %-12s %3ss\n' "$name" "$((SECONDS - start))"
    tail -n 30 "$log" | sed 's/^/      /'
    failed+=("$name")
  fi
}

layering() {
  local deps bad=0
  command -v jq >/dev/null || { echo "jq is not installed"; return 1; }
  deps=$(cargo metadata --no-deps --format-version 1 | jq -r '
    .packages[] | .name as $crate
    | .dependencies[] | select(.path != null or (.name | test("^gpui"))) | "\($crate) \(.name)"') || return 1
  while read -r crate dep; do
    case "$crate:$dep" in
      snak-teams:snak-chat | snak-demo:snak-chat | snak-mcp:snak-chat | snak-mcp:snak-teams) ;;
      # Calls, per docs/decisions/0001-calls.md: only snak-teams drives the call
      # crates, which stack rtp and ice under media under calls.
      snak-teams:snak-calls | snak-calls:snak-rtp | snak-calls:snak-ice | snak-calls:snak-media | snak-media:snak-rtp) ;;
      # The composer is a GPUI widget for any app, per docs/decisions/0003-composer-crate.md:
      # GPUI Kit and nothing from Snak.
      snak-composer:gpui-kit) ;;
      snak-app:snak-calls | snak-app:snak-rtp | snak-app:snak-ice | snak-app:snak-media) echo "$crate must not depend on $dep"; bad=1 ;;
      snak-app:snak-devtools) echo "$crate must not depend on $dep"; bad=1 ;;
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
  base=$(git merge-base HEAD origin/main 2>/dev/null) || { echo "no origin/main to compare with"; return "$SKIPPED"; }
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
step calls cargo clippy -p snak-app --all-targets --features calls -- -D warnings
step teams-lint cargo clippy -p snak-teams --all-targets --features calls -- -D warnings
step devtools cargo clippy -p snak-app --all-targets --features devtools -- -D warnings
$run_tests && step test cargo test --workspace
$run_tests && step calls-test cargo test -p snak-calls -p snak-media --all-features
$run_tests && step teams-calls cargo test -p snak-teams --features calls
$run_tests && step devtools-test cargo test -p snak-app --features devtools
step layering layering
step changeset changeset
if command -v changesetter >/dev/null; then
  step changesets changesetter status
else
  printf 'SKIP  %-12s %s\n' changesets "changesetter is not installed"
fi

if [ ${#failed[@]} -gt 0 ]; then
  echo "failed: ${failed[*]}"
  exit 1
fi
echo "all checks passed"
