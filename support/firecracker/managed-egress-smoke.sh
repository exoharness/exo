#!/usr/bin/env bash
set -euo pipefail

exec bash "$(dirname "${BASH_SOURCE[0]}")/egress-smoke.sh" \
  egress::tests::managed_firecracker_egress_live
