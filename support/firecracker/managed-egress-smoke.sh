#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
cd "$repo_root"
if [[ "$(uname -s)" == Darwin ]]; then
  cargo test -p exoharness --features firecracker --lib \
    egress::tests::managed_firecracker_egress_live -- --exact --ignored --nocapture
  exit
fi
exec bash "$repo_root/support/firecracker/egress-smoke.sh" \
  egress::tests::managed_firecracker_egress_live
