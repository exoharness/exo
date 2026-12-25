#!/usr/bin/env bash
# One-time setup, from this folder (eval/tau): τ-bench v1.0.1 with its Python environment, the sandbox runtime for
# τ's knowledge-base shell tool, and EXO built from this repository. No model calls.
#
#   ./setup.sh
#
# Needs: git, uv, Node 22+ with npm, pnpm 10, rustup, Docker (EXO's sandboxes), ripgrep (τ's shell tool).
# $TAU_DIR puts the τ checkout elsewhere (default ./tau2-bench); the other scripts read the same variable.
set -euo pipefail
cd "$(dirname "$0")"

TAU_DIR="${TAU_DIR:-$PWD/tau2-bench}"
TAU_TAG=v1.0.1
TASKS_SHA256=213c7f3e6dc0420b1184ee271e39e38c6ece3c43edfa362db49a560828ebd543
RUST=1.95   # mise.toml at the repository root

for tool in git uv npm pnpm rustup docker rg; do
  command -v "$tool" >/dev/null || { echo "missing: $tool" >&2; exit 1; }
done

echo "== τ-bench $TAU_TAG in $TAU_DIR"
if [ ! -d "$TAU_DIR" ]; then
  git clone --depth 1 --branch "$TAU_TAG" https://github.com/sierra-research/tau2-bench "$TAU_DIR"
fi
(cd "$TAU_DIR" && uv sync --extra knowledge && uv pip install boto3==1.44.3)
got=$(shasum -a 256 "$TAU_DIR/data/tau2/domains/banking_knowledge/tasks.json" | cut -d' ' -f1)
[ "$got" = "$TASKS_SHA256" ] || { echo "τ banking tasks differ from the ones used (sha256 $got)" >&2; exit 1; }

echo "== sandbox runtime for τ's shell tool"
npm install --no-audit --no-fund

echo "== EXO (Rust $RUST; target/ is about 5.5 GB)"
rustup toolchain install "$RUST" --profile minimal
(cd ../.. && pnpm install --frozen-lockfile && cargo "+$RUST" build -p exo)

echo "== model-free tests"
"$TAU_DIR/.venv/bin/python" test_bedrock_shim.py
"$TAU_DIR/.venv/bin/python" test_exo_agent.py | tail -1
"$TAU_DIR/.venv/bin/python" test_self_edit.py
echo "setup done"
