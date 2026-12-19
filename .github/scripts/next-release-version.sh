#!/usr/bin/env bash
set -euo pipefail

bump="$1" candidate="$2" branch="$3" current="$4"

fail() {
  echo "::error::$1" >&2
  exit 1
}

highest_stable() { grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | sort -V | tail -n 1; }

[[ "$current" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || fail "the current version '$current' is not MAJOR.MINOR.PATCH"
major="${BASH_REMATCH[1]}" minor="${BASH_REMATCH[2]}" patch="${BASH_REMATCH[3]}"

case "$bump" in
  major) target="$((major + 1)).0.0" ;;
  minor) target="$major.$((minor + 1)).0" ;;
  patch) target="$major.$minor.$((patch + 1))" ;;
  *) fail "unknown version bump '$bump'" ;;
esac

case "$branch" in
  main) ;;
  release/*)
    [[ "$target" == "${branch#release/}".* ]] || fail "$branch cannot publish $target"
    ;;
  *) fail "releases run from main or release/MAJOR.MINOR, not from '$branch'" ;;
esac

tags="$(git tag --list 'v*')"
if grep -qxF "v$target" <<< "$tags"; then
  fail "v$target is already published"
fi

last_candidate="$(sed -nE "s/^v${target//./\\.}-rc\.([0-9]+)$/\1/p" <<< "$tags" | sort -n | tail -n 1)"
previous="$(git tag --merged HEAD | highest_stable || true)"

version="$target"
latest=false
if [[ "$candidate" == true ]]; then
  version="$target-rc.$((${last_candidate:-0} + 1))"
else
  if [[ "$bump" != patch && -z "$last_candidate" ]]; then
    fail "publish a candidate of $target first: run this workflow with 'candidate' ticked"
  fi
  if [[ "$(printf '%s\n' "$tags" "v$target" | highest_stable)" == "v$target" ]]; then
    latest=true
  fi
fi

echo "version=$version"
echo "candidate=$candidate"
echo "latest=$latest"
echo "previous_tag=$previous"
echo "last_candidate_tag=${last_candidate:+v$target-rc.$last_candidate}"
