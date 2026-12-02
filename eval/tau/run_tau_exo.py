"""Run τ's own CLI with the EXO agent registered, so EXO runs use exactly the code path of τ's plain agent.

    EXO_ROOT=state/smoke EXO_ARM=exo EXO_FRESH=1 AWS_REGION_NAME=us-east-1 \
    tau2-bench/.venv/bin/python run_tau_exo.py run \
        --domain banking_knowledge --retrieval-config alltools --agent exo_agent \
        --agent-llm claude-haiku-5-5 --agent-llm-args '{}' \
        --user-llm bedrock/us.openai.gpt-5.4 --user-llm-args '{"reasoning_effort":"low"}' \
        --task-ids task_001 --num-trials 1 --max-steps 200 --max-concurrency 1 --save-to exo-smoke

Everything after `run_tau_exo.py` is passed to `tau2` unchanged. What this adds:
- `node_modules/.bin` (from setup.sh) on PATH, for `srt`, the sandbox of τ's KB shell tool; `rg` must be installed.
- agent `exo_agent`: exo_agent.py ExoTauAgent. $EXO_ROOT (required) holds EXO's agent and everything it learns;
  `--agent-llm` is the model EXO runs (override with $EXO_MODEL).
- $EXO_ROUTE: `bedrock` (default) serves EXO's Claude calls from Bedrock through bedrock_shim.py, with the Bedrock
  model ids in bedrock_shim.MODEL_IDS; `anthropic` uses Anthropic's API with the key in $EXO_KEY_ENV (default
  ANTHROPIC_API_KEY).
- $EXO_ARM: `exo` (full EXO), `control` (the EXO paper's Control: no policy-editing tools) or `exo-code` (full
  EXO plus editing its own harness source). Required when a root is first set up; after that the root's own arm is used, and a different $EXO_ARM is refused.
- $EXO_FRESH=1: every trial runs in its own copy of $EXO_ROOT/template, so nothing carries over (smoke test,
  held-out testing). Without it, all trials share $EXO_ROOT and EXO learns across them in order (training, driven
  by train_exo.py, which also sends the feedback turn after each task).
Always pass --max-concurrency 1 (τ's default is 3): EXO trials run one at a time, and a second concurrent trial is
refused.
"""
import os
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
os.environ["PATH"] = f"{HERE / 'node_modules' / '.bin'}{os.pathsep}{os.environ['PATH']}"

from exo_agent import ExoTauAgent
from tau2.cli import main
from tau2.registry import registry


def create_exo_agent(tools, domain_policy, **kwargs):
    root = os.environ.get("EXO_ROOT")
    if not root:
        raise SystemExit("set EXO_ROOT to the EXO state folder for this run (for example state/smoke)")
    return ExoTauAgent(tools=tools, domain_policy=domain_policy, llm=kwargs.get("llm"),
                       llm_args=kwargs.get("llm_args") or {}, exo_root=root,
                       model=os.environ.get("EXO_MODEL") or kwargs.get("llm"),
                       arm=os.environ.get("EXO_ARM"),
                       route=os.environ.get("EXO_ROUTE", "bedrock"),
                       key_env=os.environ.get("EXO_KEY_ENV", "ANTHROPIC_API_KEY"),
                       fresh=os.environ.get("EXO_FRESH") == "1")


if __name__ == "__main__":
    registry.register_agent_factory(create_exo_agent, "exo_agent")
    sys.argv[0] = "tau2"
    sys.exit(main())
