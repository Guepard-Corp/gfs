#!/usr/bin/env bash
set -euo pipefail

mapfile -t targets < <(
  cargo metadata --locked --format-version 1 --no-deps |
    jq -r '.packages[].targets[] | select(.kind == ["test"] and .test) | .name' |
    sort -u
)

for name in "$@"; do
  if ! printf '%s\n' "${targets[@]}" | grep -qxF -- "$name"; then
    echo "::error::no integration test target named $name" >&2
    exit 1
  fi
done

args=()
for name in "${targets[@]}"; do
  if ! printf '%s\n' "$@" | grep -qxF -- "$name"; then
    args+=(--test "$name")
  fi
done

exec cargo test --locked --workspace --bins "${args[@]}"
