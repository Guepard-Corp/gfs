#!/usr/bin/env bash
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/next-release-version.sh"
repo="$(mktemp -d)"
trap 'rm -rf "$repo"' EXIT
cd "$repo"
git init -q -b main
commit() { git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -q --allow-empty -m "$1"; }

failures=0
expect() {
  local name="$1" expected="$2"
  shift 2
  local actual
  actual="$("$script" "$@" 2>&1 | paste -sd ' ' -)" || true
  if [[ "$actual" == *"$expected"* ]]; then
    echo "ok   $name"
  else
    echo "FAIL $name: expected '$expected', got '$actual'"
    failures=$((failures + 1))
  fi
}

commit one
git tag v0.8.0
commit two
git tag v0.8.1

expect "the first candidate is rc.1 and never latest" \
  "version=0.9.0-rc.1 candidate=true latest=false previous_tag=v0.8.1 last_candidate_tag=" minor true main 0.8.1
expect "a minor release without a candidate is refused" "publish a candidate of 0.9.0 first" minor false main 0.8.1
expect "a patch release needs no candidate" "version=0.8.2 candidate=false latest=true previous_tag=v0.8.1" patch false main 0.8.1
expect "a feature branch cannot release" "not from 'feat/x'" patch false feat/x 0.8.1
expect "a candidate left in Cargo.toml is refused" "is not MAJOR.MINOR.PATCH" minor true main 0.9.0-rc.1

for n in 1 2 9 10; do git tag "v0.9.0-rc.$n"; done
expect "candidates are numbered by value, not by text" "version=0.9.0-rc.11 " minor true main 0.8.1
expect "the release follows its last candidate and lists changes since the last release" \
  "version=0.9.0 candidate=false latest=true previous_tag=v0.8.1 last_candidate_tag=v0.9.0-rc.10" minor false main 0.8.1
expect "candidates of one version do not count for another" "publish a candidate of 1.0.0 first" major false main 0.8.1

git checkout -q -b release/0.8
commit fix
expect "an urgent fix becomes latest while 0.9.0 is only a candidate" \
  "version=0.8.2 candidate=false latest=true previous_tag=v0.8.1" patch false release/0.8 0.8.1
expect "a release branch cannot publish another minor" "release/0.8 cannot publish 0.9.0" minor true release/0.8 0.8.1
git tag v0.8.2
expect "an existing version is refused" "v0.8.2 is already published" patch false release/0.8 0.8.1

git checkout -q main
commit three
git tag v0.9.0
git checkout -q release/0.8
expect "a fix of an older minor does not become latest" \
  "version=0.8.3 candidate=false latest=false previous_tag=v0.8.2" patch false release/0.8 0.8.2

exit "$((failures > 0))"
