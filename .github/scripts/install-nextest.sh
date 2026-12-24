#!/usr/bin/env bash
set -euo pipefail

version=0.9.152
sha256=d039b43c3e0958441b6ad0a39c8884d018b3d2e8fb9928f209074b1100b5e17a

archive="$(mktemp)"
trap 'rm -f "$archive"' EXIT
curl --fail --location --silent --show-error --retry 3 --output "$archive" \
  "https://get.nexte.st/$version/x86_64-unknown-linux-gnu.tar.gz"
echo "$sha256  $archive" | sha256sum --check --quiet
tar -xzf "$archive" -C "${CARGO_HOME:-$HOME/.cargo}/bin" cargo-nextest
cargo nextest --version
