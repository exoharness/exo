"""Run an EXO arm (exo-code, exo or control) through the two phases of EXO's SREGym evaluation (sre-gym branch,
eval/sregym): learn on training tasks in order with the grader's feedback after each, then continue as the same agent
on held-out tasks with no feedback.

    tau2-bench/.venv/bin/python train_exo.py train --arm exo-code --label L --seed 300 --passes 1 --model M --effort E
    tau2-bench/.venv/bin/python train_exo.py test --label L --tasks-file data/heldout36.txt

Run from this folder after setup.sh; $TAU_DIR overrides the τ checkout (default ./tau2-bench).

Both phases use one EXO root, exo/state/<label>/root, and run tasks one at a time, each a fresh conversation of the
same agent, so memory, skills, tools and harness changes carry forward. Each task is one τ run of run_tau_exo.py with
the settings of the baseline runs (alltools retrieval, customer GPT 5.4 on Bedrock at low effort, 1 trial, max 200
steps). Training tasks: data/train61.txt.
Every turn carries the runner's task brief (exo_agent.TASK_BRIEF).

train: each pass runs every task once, in an order fixed by the seed. After τ grades a task, its conversation gets
one reflection turn: the runner's reflection prompt (REFLECTION, word for word but for the domain) followed by the
grades as JSON (τ's reward, database match, and every expected action, marked as the agent's or the customer's and
whether it was made). τ tools are not run during that turn. Ledger: exo/state/<label>/ledger.jsonl.

test: the learn phase's root is first copied to exo/state/<label>/after-learn (a record), then the same agent runs
the held-out tasks in a seed-fixed order with reflection off, so no grades are revealed, as in the runner's test
phase. Ledger: exo/state/<label>/test-ledger.jsonl. Both ledgers have one line per task and a rerun resumes.

freeze (earlier method, kept for the first Haiku runs): copies the root to exo/state/<label>/test/template for
held-out trials that each start from it (EXO_ROOT=exo/state/<label>/test EXO_FRESH=1).
"""
import argparse
import json
import os
import random
import signal
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from exo_agent import audit_created_tools, audit_harness, check_resources, clone_tree  # noqa: E402
TAU = Path(os.environ.get("TAU_DIR", HERE / "tau2-bench"))
PY = TAU / ".venv" / "bin" / "python"
STATE = HERE / "state"
MODEL = "claude-haiku-5-5"  # default; --model picks another (a name in bedrock_shim.MODEL_IDS)
# Customer simulator: GPT 5.4 on Bedrock at low effort (the τ leaderboard uses GPT-5.2, which Bedrock does not serve).
# Every arm compared with EXO must be run with the same simulator.
# $TAU_USER_LLM / $TAU_USER_LLM_ARGS pick another simulator; results are then not comparable with the published ones.
USER_LLM = os.environ.get("TAU_USER_LLM", "bedrock/us.openai.gpt-5.4")
USER_LLM_ARGS = os.environ.get("TAU_USER_LLM_ARGS", '{"reasoning_effort":"low"}')

# The reflection prompt of EXO's SREGym runner (REFLECTION_OPENING + _SELF_MODIFICATION or _MEMORY_ONLY + _CLOSING,
# then the grades as JSON), word for word except for the domain: incident -> conversation, and the live cluster it
# could inspect -> a customer who has left and bank tools that no longer run (τ cannot keep the conversation's
# environment up for inspection). The full EXO arm without code editing (exo) gets the self-modification sentence
# without the code clause.
REFLECTION_OPENING = (
    "This conversation has been graded; the results are below. The customer has left, and the bank's tools no longer "
    "run for this conversation. What the conversation cost you is in your own event log: each messages event from "
    "list_conversation_events carries token counts and cost_usd for one model call.\n\n"
    "If anything from this conversation would help you get future conversations right, or handle them faster or more "
    "cheaply, ")
REFLECTION_ACT = {
    "exo-code": "act on it now: remember it, build a tool, add a skill, or change your own policy or implementation "
                "(code changes take effect after rebuild_and_restart_exo). Only durable changes carry forward; what "
                "you say in this reply does not.",
    "exo": "act on it now: remember it, build a tool, or add a skill. Only durable changes carry forward; what you say "
           "in this reply does not.",
    "control": "remember it now. Only what you store carries forward; what you say in this reply does not.",
}
REFLECTION_CLOSING = " If nothing is worth keeping, say so and stop.\n\nGrader feedback:\n"


def mid_train():
    return (HERE / "data" / "train61.txt").read_text().split()


def order(tasks, seed, pass_):
    shuffled = sorted(tasks)
    random.Random(f"{seed}-{pass_}").shuffle(shuffled)
    return shuffled


def grades(sim):
    """τ's grade for one conversation, as the JSON the reflection turn shows."""
    info = sim.get("reward_info") or {}
    db = info.get("db_check")
    return {"reward": info.get("reward") or 0.0, "database_matches": None if db is None else bool(db.get("db_match")),
            "expected_actions": [{"by": "customer" if c["action"].get("requestor") == "user" else "agent",
                                  "action": c["action"]["name"], "arguments": c["action"].get("arguments") or {},
                                  "made": bool(c.get("action_match"))} for c in info.get("action_checks") or []]}


def reflection_text(sim, arm):
    return REFLECTION_OPENING + REFLECTION_ACT[arm] + REFLECTION_CLOSING + json.dumps(grades(sim), indent=2) + "\n"


def thread_of(sim):
    for message in sim.get("messages") or []:
        thread = (message.get("raw_data") or {}).get("exo_thread")
        if thread:
            return thread
    return None


def usage(root, thread):
    total = {}
    log = root / "model-usage.jsonl"
    for line in log.read_text().splitlines() if log.exists() else []:
        row = json.loads(line)
        if row["label"] in (thread, f"{thread}/feedback"):
            for key, value in row.items():
                if key.endswith("tokens"):
                    total[key] = total.get(key, 0) + value
            total["model_calls"] = total.get("model_calls", 0) + 1
    return total


def run_task(label, root, arm, task, save, seed, model):
    """One τ conversation by the agent in root; returns τ's graded simulation. τ does not retry (a retry would rerun
    the task on the shared root, keeping what the failed attempt changed); a failed conversation stops the run. A
    task whose τ run finished before an interruption is read back, not run again."""
    saved = TAU / "data" / "simulations" / save / "results.json"
    if saved.exists():
        return checked(json.loads(saved.read_text())["simulations"][0], save)
    env = dict(os.environ, EXO_ROOT=str(root), EXO_ARM=arm, AWS_REGION_NAME="us-east-1",
               PATH=f"{HERE / 'node_modules' / '.bin'}:{os.environ['PATH']}")  # srt for τ's KB shell sandbox
    cmd = [str(PY), str(HERE / "run_tau_exo.py"), "run", "--domain", "banking_knowledge",
           "--retrieval-config", "alltools", "--agent", "exo_agent", "--agent-llm", model, "--agent-llm-args", "{}",
           "--user-llm", USER_LLM, "--user-llm-args", USER_LLM_ARGS, "--task-ids", task,
           "--num-trials", "1", "--max-steps", "200", "--max-concurrency", "1", "--max-retries", "0", "--save-to", save,
           "--seed", str(seed)]
    with open(STATE / label / "tau.log", "a") as log:
        subprocess.run(cmd, cwd=HERE, env=env, stdout=log, stderr=subprocess.STDOUT, check=True)
    return checked(json.loads(saved.read_text())["simulations"][0], save)


def checked(sim, save):
    if "infrastructure" in str(sim.get("termination_reason")).lower() or not sim.get("messages"):
        raise SystemExit(f"stopped: τ run {save} failed ({sim.get('termination_reason')}); see tau.log. Remove "
                         f"data/simulations/{save} before resuming.")
    return sim


def send_feedback(root, thread, text):
    """One EXO turn in the task's own conversation. τ tools stay registered (same harness) but are not run."""
    from bedrock_shim import BedrockShim
    from exo_agent import SHIM_PORT, Bridge, ExoCli
    exo = ExoCli(root)
    shim = BedrockShim(port=SHIM_PORT)
    bridge = Bridge(json.loads((root / "tau-tools.json").read_text()), closed=True)
    try:
        shim.log_to(root / "model-usage.jsonl", f"{thread}/feedback")
        process = exo.send(thread, text, {"TAU_BRIDGE_URL": bridge.url})
        try:
            _, stderr = process.communicate(timeout=900)
        except subprocess.TimeoutExpired:  # as the runner does: record it and go on to the next task
            os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
            return "[feedback turn timed out after 900 s]"
        return exo.last_reply(thread) if process.returncode == 0 else f"[feedback turn failed: {stderr.strip()[-500:]}]"
    finally:
        bridge.close()
        shim.close()


def run_phase(label, arm, model, seed, schedule, ledger_path, reflect):
    """Run (pass, position, task) items in order on the label's root, skipping those already in the ledger; with
    reflect, each conversation gets the reflection turn."""
    root = STATE / label / "root"
    done = {(r["pass"], r["task"]) for r in map(json.loads, ledger_path.read_text().splitlines())} \
        if ledger_path.exists() else set()
    phase = "learn" if reflect else "test"
    for pass_, position, task in schedule:
        if (pass_, task) in done:
            continue
        resources = check_resources(HERE)  # stops the run on low disk or leftover processes/sandboxes
        save = f"exo-{label}-{phase if phase == 'test' else f'p{pass_}'}-{position:03d}-{task}"
        sim = run_task(label, root, arm, task, save, seed, model)
        thread = thread_of(sim)
        reward = (sim.get("reward_info") or {}).get("reward") or 0.0
        text = reflection_text(sim, arm) if reflect else None
        reply = (send_feedback(root, thread, text) if thread else "[no EXO thread: feedback not sent]") if reflect else None
        row = {"phase": phase, "model": model, "effort": os.environ.get("EXO_EFFORT"), "pass": pass_, "position": position, "task": task, "reward": reward, "thread": thread,
               "termination": sim.get("termination_reason"), "tau_run": save, "feedback": text,
               "reply": reply, "usage": usage(root, thread), "created_tools": audit_created_tools(root),
               "harness": audit_harness(root), "resources": resources}
        with open(ledger_path, "a") as f:
            f.write(json.dumps(row) + "\n")
        print(f"{phase} {position}/{len(schedule)} {task}: reward {reward} ({row['usage'].get('model_calls', 0)} model "
              "calls)", flush=True)
        risky = [t for t in row["created_tools"] if t["risky"]]
        if risky:
            raise SystemExit(f"stopped: EXO created tools with host access, inspect before continuing: {risky}")
        risky = [f for f in (row["harness"] or {}).get("changed", []) if f["risky"]]
        if risky:
            raise SystemExit(f"stopped: EXO's harness edits reach beyond its conversation, inspect: {risky}")


def settings(label, **values):
    """The run's fixed settings (state/<label>/run.json): written on the first train, checked on every later call,
    and applied (EXO_EFFORT reaches the shim in this process and in τ's). A resume or test phase cannot run with a
    different model, effort or arm."""
    path = STATE / label / "run.json"
    saved = json.loads(path.read_text()) if path.exists() else None
    if saved is None:
        if "model" not in values:
            raise SystemExit(f"{path} is missing: run train first")
        path.write_text(json.dumps(values, indent=2))
        saved = values
    for key in ("model", "effort", "arm", "tasks", "passes", "seed"):
        if key in values and values[key] != saved.get(key):
            raise SystemExit(f"{label} was run with {key}={saved.get(key)!r}, not {values[key]!r}")
    if saved["effort"]:
        os.environ["EXO_EFFORT"] = saved["effort"]
    else:
        os.environ.pop("EXO_EFFORT", None)
    return saved


def remove_sandboxes(label, ledgers):
    """Remove the Docker containers of the label's EXO sandboxes (EXO leaves them running)."""
    from exo_agent import ExoCli
    exo = ExoCli(STATE / label / "root")
    threads = [r["thread"] for path in ledgers if path.exists()
               for r in map(json.loads, path.read_text().splitlines()) if r["thread"]]
    removed = 0
    for sandbox in sorted({s for t in threads for s in exo.sandbox_ids(t)}):
        found = subprocess.run(["docker", "ps", "-aq", "--filter", f"label=exo.sandbox.key={sandbox}"],
                               capture_output=True, text=True).stdout.split()
        if found:
            subprocess.run(["docker", "rm", "-f", *found], capture_output=True)
            removed += len(found)
    return removed


def train(args):
    tasks = args.tasks.split(",") if args.tasks else mid_train()
    (STATE / args.label).mkdir(parents=True, exist_ok=True)
    settings(args.label, model=args.model, effort=None if args.effort == "none" else args.effort, arm=args.arm, tasks=tasks, passes=args.passes,
             seed=args.seed)
    schedule = [(p, (p - 1) * len(tasks) + k, task) for p in range(1, args.passes + 1)
                for k, task in enumerate(order(tasks, args.seed, p), 1)]
    run_phase(args.label, args.arm, args.model, args.seed, schedule, STATE / args.label / "ledger.jsonl", reflect=True)


def test(args):
    """The same agent continues on the held-out tasks, with no reflection, as in the runner's test phase."""
    folder = STATE / args.label
    run = settings(args.label)
    learned_rows = len((folder / "ledger.jsonl").read_text().splitlines()) if (folder / "ledger.jsonl").exists() else 0
    if learned_rows != len(run["tasks"]) * run["passes"] and not (folder / "after-learn").exists():
        raise SystemExit(f"learn phase incomplete ({learned_rows} of {len(run['tasks']) * run['passes']} tasks)")
    arm = run["arm"]
    learned = folder / "after-learn"
    if not learned.exists():
        clone_tree(folder / "root", learned)  # a record of the agent as the learn phase left it
    tasks = Path(args.tasks_file).read_text().split()
    schedule = [(1, k, task) for k, task in enumerate(order(tasks, run["seed"], "test"), 1)]
    run_phase(args.label, arm, run["model"], run["seed"], schedule, folder / "test-ledger.jsonl", reflect=False)
    removed = remove_sandboxes(args.label, [folder / "ledger.jsonl", folder / "test-ledger.jsonl"])
    print(f"test done; removed {removed} sandbox container(s)")


def freeze(args):
    """Copy the trained root for testing, then remove the training sandbox's Docker containers (EXO leaves them
    running; the files EXO kept there are not part of the frozen state, as in a fresh test copy's new sandbox)."""
    folder = STATE / args.label
    root, target = folder / "root", folder / "test" / "template"
    if target.exists():
        raise SystemExit(f"{target} exists; a frozen root is never overwritten")
    clone_tree(root, target)
    removed = remove_sandboxes(args.label, [folder / "ledger.jsonl"])
    print(f"frozen: {target} (held-out: EXO_ROOT={target.parent} EXO_FRESH=1); removed {removed} container(s)")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="command", required=True)
    t = sub.add_parser("train")
    t.add_argument("--arm", required=True, choices=["exo", "control", "exo-code"])
    t.add_argument("--label", required=True)
    t.add_argument("--seed", type=int, default=300)
    t.add_argument("--passes", type=int, default=3)
    t.add_argument("--model", default=MODEL, help="EXO's model (default %(default)s)")
    t.add_argument("--effort", choices=["none", "low", "medium", "high"], required=True,
                   help="Claude effort sent with every request (output_config.effort); none sends no effort")
    t.add_argument("--tasks", help="comma list of task ids (default: the 61 mid-train tasks)")
    h = sub.add_parser("test")
    h.add_argument("--label", required=True)
    h.add_argument("--tasks-file", required=True, help="held-out task ids, whitespace-separated")
    f = sub.add_parser("freeze")
    f.add_argument("--label", required=True)
    args = ap.parse_args()
    {"train": train, "test": test, "freeze": freeze}[args.command](args)


if __name__ == "__main__":
    main()
