"""Measure EXO runs the way the EXO paper reports them, from files already on disk (no model calls).

    tau2-bench/.venv/bin/python report_exo.py LABEL [LABEL ...] [--baseline "plain Opus=RUN" ...] [--json out.json]

For each EXO label: state/<label>/ledger.jsonl and model-usage.jsonl (training), τ's results for every training
task (exo-<label>-p<pass>-...) and for the held-out tasks (state/<label>/test-ledger.jsonl, or the τ run
<label>-test36 of the earlier method). A baseline is any τ run, given as NAME=RUN where RUN is a save name under
τ's data/simulations or a folder holding results.json; it is restricted to the same held-out tasks.

1. Held-out per trial: pass^1, input and output tokens, cached input share, model calls, wall time, agent and
   customer cost, agent cost per passed task. Plus total cost including learning (training agent + customer +
   feedback turns), as the paper separates held-out cost from total cost.
2. Training curve in blocks of positions: passes, model calls per task, input tokens per call (grows with saved
   memory), cached input share. The paper's AppWorld EXO raised its cached share from 57.5% to 86.1%.
3. Transfer distance: for each held-out task, its case type, how many training tasks share it, and the closest
   training task (0.6 x Jaccard of the reference tools + 0.4 x Jaccard of the required documents, from τ's
   public task file). Pass counts per arm by closeness. In the paper's AppWorld, held-out tasks
   are variants of the training scenarios.
"""
import argparse
import json
import os
import re
from collections import defaultdict
from datetime import datetime
from pathlib import Path

HERE = Path(__file__).resolve().parent
TAU = Path(os.environ.get("TAU_DIR", HERE / "tau2-bench"))
SIMS = TAU / "data" / "simulations"
TASKS = TAU / "data" / "tau2" / "domains" / "banking_knowledge" / "tasks.json"
STATE = HERE / "state"
BLOCK = 10  # training positions per row of the curve

# Case types, for the transfer table: the most specific write a task's reference actions make (first match wins).
WRAPPERS = {"call_discoverable_agent_tool", "unlock_discoverable_agent_tool", "give_discoverable_user_tool",
            "call_discoverable_user_tool"}
CASE_TYPES = [
    ("cash-back", ("submit_cash_back_dispute", "update_transaction_rewards")),
    ("credit-limit", ("credit_limit_increase",)),
    ("credit-card-closure", ("log_credit_card_closure_reason", "close_credit_card_account", "apply_statement_credit",
                             "pay_credit_card_from_checking", "apply_credit_card_account_flag")),
    ("debit-card-dispute", ("file_debit_card_transaction_dispute",)),
    ("credit-card-dispute", ("file_credit_card_transaction_dispute", "order_replacement_credit_card")),
    ("debit-card-problem", ("close_debit_card", "order_debit_card", "freeze_debit_card", "activate_debit_card",
                            "reset_debit_card_pin", "clear_debit_card_fraud_alert", "temporary_debit_card_limit")),
    ("accounts-open-close", ("open_bank_account", "close_bank_account", "deposit_check", "transfer_funds_between")),
    ("card-application", ("apply_for_credit_card",)),
    ("referral", ("submit_referral",)),
    ("savings-interest", ("apply_savings_account_credit", "submit_interest_discrepancy_report")),
    ("checking-fees", ("apply_checking_account_credit",)),
    ("transfer-only", ("transfer_to_human_agent", "human_agent_transfer", "incident_transfer")),
]
READS = re.compile(r"^(get_|log_verification$|KB_|shell$|transfer_to_human_agents$)")


def results(run):
    folder = Path(run) if (Path(run) / "results.json").exists() else SIMS / run
    return json.loads((folder / "results.json").read_text())["simulations"]


def passed(sim):
    return ((sim.get("reward_info") or {}).get("reward") or 0) >= 1


def tokens(sim):
    """Agent input (all, cached included), output, cache reads (None when unknown), model calls, cost."""
    inp = out = calls = cost = 0
    cached = None
    for m in sim["messages"]:
        if m["role"] != "assistant":
            continue
        cost += m.get("cost") or 0
        u = m.get("usage") or {}
        if not u:
            continue
        if "input_tokens" in u:  # EXO: Anthropic usage from the shim, summed per τ message
            cached = (cached or 0) + u.get("cache_read_input_tokens", 0)
            inp += u.get("input_tokens", 0) + u.get("cache_read_input_tokens", 0) + u.get("cache_creation_input_tokens", 0)
            out += u.get("output_tokens", 0)
            calls += u.get("model_calls", 1)
        else:  # τ's plain agent (and other LiteLLM agents): one model call per message
            inp += u.get("prompt_tokens", 0)
            out += u.get("completion_tokens", 0)
            calls += 1
    return inp, out, cached, calls, cost


def customer_cost(sim):
    return sum(m.get("cost") or 0 for m in sim["messages"] if m["role"] == "user")


def held_out_row(sims):
    n = len(sims)
    t = [tokens(s) for s in sims]
    agent = sum(x[4] for x in t)
    wins = sum(passed(s) for s in sims)
    cached = [x[2] for x in t if x[2] is not None]
    return {"trials": n, "passed": wins, "pass^1": wins / n,
            "input_per_trial": sum(x[0] for x in t) / n, "output_per_trial": sum(x[1] for x in t) / n,
            "cached_share": sum(cached) / sum(x[0] for x in t) if cached else None,
            "calls_per_trial": sum(x[3] for x in t) / n,
            "minutes_per_trial": sum(s.get("duration") or 0 for s in sims) / n / 60,
            "agent_cost_per_trial": agent / n, "customer_cost_per_trial": sum(map(customer_cost, sims)) / n,
            "agent_cost_per_pass": agent / wins if wins else None}


def price(rows):
    """Cost of shim usage-log rows, each priced for its own Bedrock model (the log's `model` field)."""
    from litellm import cost_per_token
    total = 0.0
    for u in rows:
        prompt = u["input_tokens"] + u["cache_read_input_tokens"] + u["cache_creation_input_tokens"]
        p, c = cost_per_token(model=f"bedrock/{u['model']}", prompt_tokens=prompt, completion_tokens=u["output_tokens"],
                              cache_read_input_tokens=u["cache_read_input_tokens"],
                              cache_creation_input_tokens=u["cache_creation_input_tokens"])
        total += p + c
    return total


def held_out(label):
    """Held-out simulations: the test phase's ledger when the agent continued on (train_exo.py test), else the
    earlier method's single τ run of frozen copies (<label>-test36)."""
    ledger = STATE / label / "test-ledger.jsonl"
    if ledger.exists():
        return [results(r["tau_run"])[0] for r in map(json.loads, ledger.read_text().splitlines())]
    return results(f"{label}-test36")


def training(label):
    folder = STATE / label
    ledger = [json.loads(line) for line in (folder / "ledger.jsonl").read_text().splitlines()]
    # The root's usage log also holds the test phase when the agent continued there: keep the learn phase's threads.
    threads = {r["thread"] for r in ledger} | {f"{r['thread']}/feedback" for r in ledger}
    usage = [row for row in map(json.loads, (folder / "root" / "model-usage.jsonl").read_text().splitlines())
             if row["label"] in threads]
    customer = sum(customer_cost(results(r["tau_run"])[0]) for r in ledger)
    curve = []
    for start in range(0, len(ledger), BLOCK):
        rows = ledger[start:start + BLOCK]
        u = defaultdict(int)
        for r in rows:
            for k, v in r["usage"].items():
                u[k] += v
        inp = u["input_tokens"] + u["cache_read_input_tokens"] + u["cache_creation_input_tokens"]
        curve.append({"positions": f"{rows[0]['position']}-{rows[-1]['position']}",
                      "passed": sum(r["reward"] >= 1 for r in rows), "tasks": len(rows),
                      "calls_per_task": u["model_calls"] / len(rows),
                      "input_per_call": inp / u["model_calls"] if u["model_calls"] else 0,
                      "cached_share": u["cache_read_input_tokens"] / inp if inp else 0})
    times = [r["time"] for r in usage]
    return {"tasks": len(ledger), "passed": sum(r["reward"] >= 1 for r in ledger),
            "agent_cost": price(usage),
            "feedback_cost": price([r for r in usage if r["label"].endswith("/feedback")]), "customer_cost": customer,
            "hours": (max(times) - min(times)) / 3600, "curve": curve}


def tools_of(task):
    names = set()
    for a in task["evaluation_criteria"].get("actions") or []:
        args = a.get("arguments") or {}
        names.add(args.get("agent_tool_name") or args.get("discoverable_tool_name") or a["name"])
    return names - WRAPPERS


def case_type(tools):
    for label, keys in CASE_TYPES:
        if any(k in t for t in tools for k in keys):
            return label
    return "info-only" if not [t for t in tools if not READS.match(t)] else "other"


def jaccard(a, b):
    return len(a & b) / len(a | b) if a | b else 0.0


def transfer(held):
    """Case type and closest training task for each held-out task."""
    tasks = {t["id"]: t for t in json.loads(TASKS.read_text())}
    train = (HERE / "data" / "train61.txt").read_text().split()
    info = {tid: (tools_of(tasks[tid]), set(tasks[tid].get("required_documents") or [])) for tid in held + train}
    kind = {tid: case_type(info[tid][0]) for tid in info}
    sim = lambda a, b: round(0.6 * jaccard(info[a][0], info[b][0]) + 0.4 * jaccard(info[a][1], info[b][1]), 2)
    rows = {}
    for tid in held:
        closest = max(train, key=lambda x: sim(tid, x))
        rows[tid] = {"case_type": kind[tid], "same_type_in_training": sum(kind[x] == kind[tid] for x in train),
                     "closest": closest, "similarity": sim(tid, closest)}
    return rows


def bucket(similarity):
    return "high (>= 0.6)" if similarity >= 0.6 else "medium (0.4-0.6)" if similarity >= 0.4 else "low (< 0.4)"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("labels", nargs="+")
    ap.add_argument("--baseline", action="append", default=[], metavar="NAME=RUN",
                    help="a τ run to compare with, restricted to the same held-out tasks (repeatable)")
    ap.add_argument("--json", help="also write everything to this file")
    args = ap.parse_args()
    baselines = dict(b.split("=", 1) for b in args.baseline)

    arms = {label: held_out(label) for label in args.labels}
    held = sorted({s["task_id"] for s in next(iter(arms.values()))})
    arms |= {name: [s for s in results(run) if s["task_id"] in held] for name, run in baselines.items()}
    report = {"held_out": {name: held_out_row(sims) for name, sims in arms.items()},
              "training": {label: training(label) for label in args.labels}}
    for label, t in report["training"].items():
        h = report["held_out"][label]
        t["total_cost_incl_learning"] = (t["agent_cost"] + t["customer_cost"]
                                         + h["trials"] * (h["agent_cost_per_trial"] + h["customer_cost_per_trial"]))

    print("Held-out, per trial")
    print(f"{'arm':20}{'trials':>7}{'pass^1':>8}{'input':>9}{'output':>8}{'cached':>8}{'calls':>7}{'min':>6}"
          f"{'agent $':>9}{'cust $':>8}{'$/pass':>8}")
    for name, r in report["held_out"].items():
        cached = f"{r['cached_share']:.0%}" if r["cached_share"] is not None else "n/a"
        per_pass = f"{r['agent_cost_per_pass']:.3f}" if r["agent_cost_per_pass"] else "n/a"
        print(f"{name:20}{r['trials']:>7}{r['pass^1']:>8.1%}{r['input_per_trial'] / 1e3:>8.0f}K"
              f"{r['output_per_trial'] / 1e3:>7.1f}K{cached:>8}{r['calls_per_trial']:>7.1f}{r['minutes_per_trial']:>6.1f}"
              f"{r['agent_cost_per_trial']:>9.4f}{r['customer_cost_per_trial']:>8.4f}{per_pass:>8}")

    for label, t in report["training"].items():
        print(f"\nTraining {label}: {t['passed']}/{t['tasks']} passed, {t['hours']:.1f} h; agent ${t['agent_cost']:.2f} "
              f"(feedback turns ${t['feedback_cost']:.2f}), customer ${t['customer_cost']:.2f}; total including "
              f"held-out ${t['total_cost_incl_learning']:.2f}")
        print(f"  {'positions':10}{'passed':>8}{'calls/task':>11}{'input/call':>11}{'cached':>8}")
        for c in t["curve"]:
            print(f"  {c['positions']:10}{c['passed']:>4}/{c['tasks']:<3}{c['calls_per_task']:>11.1f}"
                  f"{c['input_per_call'] / 1e3:>10.1f}K{c['cached_share']:>8.0%}")

    report["transfer"] = transfer(held)
    by_task = {name: defaultdict(list) for name in arms}
    for name, sims in arms.items():
        for s in sims:
            by_task[name][s["task_id"]].append(passed(s))
    print("\nTransfer distance: held-out task, case type, training tasks of that type, closest training task")
    for tid, r in sorted(report["transfer"].items(), key=lambda kv: -kv[1]["similarity"]):
        marks = "  ".join(f"{name[:9]} {''.join('P' if p else '.' for p in by_task[name][tid])}"
                          for name in arms)
        print(f"  {tid} {r['case_type']:20}{r['same_type_in_training']:>3}  {r['closest']} {r['similarity']:.2f}  {marks}")
    print("\nPass rate by closeness to training")
    groups = defaultdict(list)
    for tid, r in report["transfer"].items():
        groups[bucket(r["similarity"])].append(tid)
    report["by_closeness"] = {}
    for b in ("high (>= 0.6)", "medium (0.4-0.6)", "low (< 0.4)"):
        tids = groups.get(b, [])
        rates = {name: (sum(sum(by_task[name][t]) for t in tids) / max(1, sum(len(by_task[name][t]) for t in tids)))
                 for name in arms}
        report["by_closeness"][b] = {"tasks": len(tids), **rates}
        print(f"  {b:18}{len(tids):>3} tasks  " + "  ".join(f"{n} {v:.0%}" for n, v in rates.items()))
    if args.json:
        Path(args.json).write_text(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
