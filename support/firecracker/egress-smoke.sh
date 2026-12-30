#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
test_name="${1:-egress::tests::firecracker_transparent_egress_live}"
if [[ "$(uname -s)" == Darwin ]]; then
  output="$(mktemp -d)"
  trap 'rm -rf "$output"' EXIT
  docker build --platform linux/arm64 --target tests --output "$output" \
    --file "$repo_root/support/firecracker/vm/Dockerfile" "$repo_root"
  "$repo_root/support/firecracker/vm/vm.py" exec sh -c '
    test_binary="$(mktemp -p /var/lib/exo)"
    trap "rm -f $test_binary" EXIT
    cat > "$test_binary"
    chmod 700 "$test_binary"
    "$test_binary" --exact "$1" --ignored --nocapture
  ' sh "$test_name" < "$output/exoharness-tests"
  exit
fi
if [[ "$(uname -s)" != Linux ]]; then
  echo "This smoke test requires Linux/KVM or the Firecracker VM on macOS." >&2
  exit 1
fi

cd "$repo_root"
build_output="$(mktemp)"
trap 'rm -f "$build_output"' EXIT
CARGO_TARGET_DIR="${EXO_EGRESS_TARGET_DIR:-/var/tmp/exo-egress-target}" \
  CARGO_BUILD_JOBS=2 cargo test -p exoharness --features firecracker \
  --lib --no-run --message-format=json-render-diagnostics > "$build_output"
test_binary="$(python3 - "$build_output" <<'PY'
import json
import sys

with open(sys.argv[1]) as output:
    binaries = [
        message["executable"]
        for line in output
        if (message := json.loads(line)).get("reason") == "compiler-artifact"
        and message.get("executable")
        and message["target"]["name"] == "exoharness"
    ]
if len(binaries) != 1:
    raise RuntimeError("expected exactly one Exoharness test executable")
print(binaries[0])
PY
)"
sudo -n "$test_binary" --exact "$test_name" \
  --ignored --nocapture
