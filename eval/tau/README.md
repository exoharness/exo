# EXO on τ-bench banking

[EXO](https://github.com/exoharness/exo) ("Exo: An Architecture for Self-Improving Systems at Runtime") is an
agent harness that improves itself while it works: it saves memory, writes skills and tools, and can edit its own
harness code. This folder runs EXO as an agent on τ-bench's `banking_knowledge` domain
([sierra-research/tau2-bench](https://github.com/sierra-research/tau2-bench) v1.0.1), using the EXO authors' own
learning protocol, and compares it with τ's plain agent on the same model.

τ keeps everything that decides the score: its orchestrator, the bank's database and tools, the customer simulator
and the grader. EXO only decides what the agent says and which tool it calls. EXO itself is this repository's code,
unedited; everything here lives in `eval/tau`. The published runs used EXO at commit `e1e5669`. This folder sits on a
later commit whose only change is live CPU and memory growth for Firecracker sandboxes (off by default); these
runs use Docker sandboxes.

## Results

36 held-out tasks × 1 trial, after EXO learned on the other 61 tasks of the domain (`data/`). Customer simulator:
GPT 5.4 on Bedrock at low effort, for every arm.

| Agent (Claude Opus 5.5, medium effort) | Held-out pass^1 | Agent cost per trial | Total cost                                                 |
| -------------------------------------- | --------------- | -------------------- | ---------------------------------------------------------- |
| τ plain agent                          | 52.8% (19/36)   | $0.459               | $16.5 agent                                                |
| EXO with self-editing ("Exo + Code")   | 61.1% (22/36)   | $0.489               | $81.02 incl. learning (29/61 passed while learning, 2.9 h) |

- **EXO at least matches the plain agent; the gain is not significant.** EXO passed 5 tasks the plain agent failed
  and failed 2 it passed. With one trial per arm that is a sign test p ≈ 0.45.
- **The gain came from skills, not code edits.** EXO wrote 11 skills while learning (one per case type) and used 9 of
  them on held-out tasks; each of the 5 tasks it won used one of them. Its one harness edit changed the spacing of a
  JSON argument string and cannot change any score here.
- **Learning was flat** (4, 6, 5, 5, 4, 5 passes per block of ten learning tasks). EXO learns from its failures, so
  a case type it passed by luck while learning gets no skill: it passed all 3 cash-back tasks while learning, saved
  nothing about them, and then failed all 4 held-out cash-back tasks.

Per-task outcomes for every arm: `results/per_task.csv`. Full metrics as the EXO paper reports them (tokens, cache
share, learning curve, closeness of each held-out task to training): `results/report-opus.json`.

### Earlier Haiku 5.5 runs (understated, kept for the record)

| Agent (Claude Haiku 5.5)                                | Held-out pass^1 |
| ------------------------------------------------------- | --------------- |
| τ plain agent (36 × 4, GPT-5.2 customer)                | 27.8% (40/144)  |
| EXO, memory and skills offered, never used              | 19.4% (7/36)    |
| EXO with a nudge to save what it learns ("Exo + Skill") | 27.8% (10/36)   |

Both EXO Haiku runs predate two fixes, so they understate EXO:

- **A parallel tool-call bug in our integration:** EXO showed 18 to 24% of tool calls as failed although they had
  run. The fix is described in [How it works](#how-it-works).
- **The paper's learning protocol was adopted after them:** these runs used a weaker reflection prompt.

The plain Haiku row also used a different customer simulator (GPT-5.2). Report:
`results/report-haiku.json`.

## Reproduce

Needs:

- macOS or Linux with Docker, git, [uv](https://docs.astral.sh/uv/), Node 22+ with npm, pnpm 10, rustup and
  ripgrep;
- about 8 GB of disk (the EXO build is about 5.5 GB);
- AWS credentials with Bedrock access to `us.anthropic.claude-opus-5-5` (or `claude-haiku-5-5`) and
  `us.openai.gpt-5.4`, in us-east-1 (or set `AWS_REGION_NAME`).

```bash
git clone https://github.com/exoharness/exo && cd exo/eval/tau
./setup.sh        # τ v1.0.1 + venv, sandbox runtime, EXO build, model-free tests; no model calls
```

`setup.sh` checks that τ's banking tasks are byte-identical to the ones used. `$TAU_DIR` puts τ elsewhere.

**EXO, Opus 5.5 (about $81, 3 to 4 hours, one trial at a time):**

```bash
P=tau2-bench/.venv/bin/python
$P train_exo.py train --arm exo-code --label exocode-opus --model claude-opus-5-5 --effort medium --seed 300 --passes 1
$P train_exo.py test --label exocode-opus --tasks-file data/heldout36.txt
```

**τ's plain agent, Opus 5.5 (about $17):**

```bash
cd tau2-bench && .venv/bin/tau2 run --domain banking_knowledge --retrieval-config alltools --agent llm_agent \
  --agent-llm bedrock/us.anthropic.claude-opus-5-5 \
  --agent-llm-args '{"max_tokens":16384,"output_config":{"effort":"medium"},"cache_control_injection_points":[{"location":"message","role":"system"},{"location":"message","index":-1}]}' \
  --user-llm bedrock/us.openai.gpt-5.4 --user-llm-args '{"reasoning_effort":"low"}' \
  --task-ids $(cat ../data/heldout36.txt) --num-trials 1 --max-steps 200 --save-to plain-opus && cd ..
```

**Report (no model calls):**

```bash
$P report_exo.py exocode-opus --baseline "plain Opus=plain-opus" --json my-report.json
```

The other arms use `--arm exo` (memory, skills and tools, no code edits) or `--arm control` (the paper's Control:
memory and todos only). The training order is fixed by `--seed`, but model sampling is not, so a rerun gives
different per-task outcomes.

Other routes:

- `EXO_ROUTE=anthropic` sends EXO's model calls to Anthropic's API with `$ANTHROPIC_API_KEY` instead of Bedrock. τ
  messages then record no cost.
- `TAU_USER_LLM` and `TAU_USER_LLM_ARGS` change the customer simulator. Results are then not comparable with the
  ones above.

Model-free tests (also run by `setup.sh`): `$P test_exo_agent.py` (τ bridge), `$P test_bedrock_shim.py`
(Bedrock route) and `$P test_self_edit.py` (Exo + Code's harness copy and guardian).

## Layout

| Path                                         | What it is                                                                                                                                                              |
| -------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tau_tools/tau-harness.ts`                   | Our harness: EXO's own harness (`examples/self-improving-agent/harness.ts`, imported unchanged) plus τ's agent tools behind one forwarding handler; the arm's tool set. |
| `tau_tools/guardian.ts`, `tau_tools/SELF.md` | Exo + Code only: the guardian that activates a harness edit only if it loads, and the self map EXO is shown.                                                            |
| `exo_agent.py`                               | `ExoTauAgent`, a τ agent class: the bridge (an HTTP endpoint the tool handler calls), EXO commands, fresh roots, cost, the audits of created tools and harness edits.   |
| `bedrock_shim.py`                            | Anthropic's Messages API on localhost, answered by Bedrock, with cache points and usage logging.                                                                        |
| `run_tau_exo.py`                             | τ's own CLI with `exo_agent` registered.                                                                                                                                |
| `train_exo.py`                               | The learning phase (with τ's grades after each task) and the test phase.                                                                                                |
| `report_exo.py`                              | The EXO paper's metrics from files on disk.                                                                                                                             |
| `data/`                                      | The 61 learning and 36 held-out task ids (`data/SPLIT.md`).                                                                                                             |
| `results/`                                   | Reports and per-task outcomes behind the tables above.                                                                                                                  |
| `CHANGES.md`                                 | Every fix and change, with dates and reasons.                                                                                                                           |
| `state/`                                     | Created by runs, not committed: one EXO root per run (all learned state, including a file vault).                                                                       |

## How it works

### One τ step

1. τ calls `ExoTauAgent.generate_next_message`. A customer message starts one EXO turn:
   `exo thread send tau <thread> "<message>"`.
2. During the turn, EXO's model may call its own tools. These stay inside EXO.
3. When it calls a τ tool, the handler in `tau-harness.ts` POSTs `{name, arguments}` to the bridge and waits:
   - the agent returns the call to τ as an assistant tool call, and τ runs it;
   - τ's ToolMessage comes back in the next `generate_next_message` and goes to the waiting handler as the tool
     result.
4. When the turn ends, its last assistant text goes to τ as the message to the customer:
   - A turn that ends without text sends a fixed fallback line (noted in `raw_data`).
   - An EXO failure or a 900 s timeout raises, as a model error does for τ's plain agent.
5. Every reply carries the usage and cost of EXO's model calls since the previous reply, so τ's results record agent
   cost for EXO as they do for any agent.

EXO is sent one tool call per model response (`disable_parallel_tool_use`). With parallel calls, EXO's history
rebuild marks every call but the last as "did not complete before the previous turn ended", although it ran
(`crates/executor/src/message_history.rs`).

### Setup choices

So that EXO runs as its authors evaluate it, on the same model as the plain agent and with τ unchanged:

- **Agent spec** (written into the root as `tau.md`):
  - EXO's own harness via `tau-harness.ts`;
  - `tool_creation` on for EXO, off for Control;
  - `max_output_tokens: 16384` (EXO's default of 4,096 cuts long tool calls);
  - as instructions, the exact system prompt τ gives every agent (τ's agent instructions plus the bank's policy).
- **Starting prompt: τ's basic prompt.**
  - EXO's own harness prompt was written for a personal assistant running a computer (identity, chat-app rules,
    scheduling, snapshots, web access, "the user is testing Exo"). In a first smoke run it cost tasks against the
    plain agent.
  - So EXO starts where τ's plain agent starts: τ's prompt, plus EXO's own instructions for the learning tools each
    arm keeps, plus EXO's per-turn blocks (saved memory, todo list, installed skills).
- **Model: Bedrock through `bedrock_shim.py`** (default `EXO_ROUTE=bedrock`).
  - EXO has no Bedrock support, but it calls Claude through the Anthropic SDK with a configurable `base_url`.
  - Bedrock takes the same body (minus `model` and `stream`, plus `anthropic_version`) and streams the same events,
    so the shim passes each request through, using the usual AWS credentials.
  - It listens on 127.0.0.1:8788 (`EXO_SHIM_PORT`). The vault secret is a placeholder allowed only for that
    origin.
- **Prompt caching, added by the shim.** EXO sets no cache points. The shim marks three: the last tool, the end of
  the system prompt, and the latest message. Caching changes cost and speed, not output. `EXO_CACHE=0` turns it
  off.
- **Cost:** priced with LiteLLM's `cost_per_token` for the model's Bedrock id, as τ prices its plain agent. Every
  model call is also logged to `<root>/model-usage.jsonl`.
- **τ tools:**
  - The bridge serves τ's tool schemas for the run's retrieval setting. EXO's model API needs strict schemas, so the
    harness converts them (every property required, optional ones nullable) and drops nulls before forwarding.
  - τ's tools keep their names, because τ's policy refers to them by name.
  - EXO's own sandbox shell is shown as `sandbox_shell`. A sandbox command that has not finished in 120 s returns a
    timeout result.
- **τ results verbatim (disclosed deviation).**
  - EXO compacts every tool result over 8,000 characters to a 4,000-character preview, and keeps the rest in an
    artifact none of its tools can read.
  - Most τ knowledge-base searches are longer than that, so EXO would see about 3 of 10 hits.
  - So τ results skip EXO's compaction and reach the model exactly as they reach τ's plain agent. EXO's own tools
    keep its compaction.
- **EXO tools left out, every arm:**
  - `web_search` and `web_fetch`: no benefit on τ, and they could reach public τ material;
  - `rebuild_and_restart_exo`: it acts on the host;
  - scheduled tasks and sandbox snapshots: no use in a conversation.

  Control keeps exactly the paper's list: `sandbox_shell`, `todowrite`, `remember`, `forget`.

- **Sandbox:** Docker (`ubuntu:24.04`), one per agent root, with no network. It gets EXO's resource cap (2 vCPU,
  1 GiB). Model calls are made on the host, not in the sandbox.
- **Host-side code.**
  - EXO's harness runs on the host (Node). It keeps the tools it creates in `.exo` at the repository root, which is
    pointed at the current root before every turn, so created tools belong to one root and are never shared between runs.
  - EXO's processes get a minimal environment, with no cloud keys.
  - Created tools still run on the host, so after every learning task `audit_created_tools` flags any host access
    (files, environment, network, τ paths), and `train_exo.py` stops for inspection.
- **One trial at a time.** EXO needs `--max-concurrency 1`, because learning is in order and the root and shim are
  shared. A second concurrent trial is refused.
- **Secrets:** stored in a file-backed vault inside the root, so a root is self-contained. This is why `state/` is
  never committed.

Differences from τ's plain agent that remain:

- EXO does not see τ's opening "Hi! How can I help you today?", which τ inserts without calling the agent.
- Several τ tool calls in one model response become separate τ steps.

### Method: EXO's own SREGym protocol

This follows the EXO authors' SREGym runner (branch `sre-gym`, commit `c8d77c5e`, `eval/sregym/`), with only domain
words changed (incident → customer conversation):

- **Task brief on every turn** (`exo_agent.TASK_BRIEF`): the runner's text, inviting EXO to modify itself to handle
  this task and later ones more efficiently, and saying that "Your top goal is to get the right answer." Control
  gets the runner's memory-only brief.
- **Reflection after each learning task** (`train_exo.REFLECTION_*`): the runner's prompt ("If anything from this
  conversation would help you get future conversations right... act on it now"), then τ's grades as JSON:
  - the reward and whether the database matches;
  - every expected action, the agent's or the customer's, and whether it was made.

  τ cannot keep the conversation's environment up for inspection, so the prompt says the customer has left.

- **Test phase continues the same agent** (`train_exo.py test`):
  - the held-out tasks run in a seed-fixed order with no reflection, so no grades are shown;
  - the agent can still change itself;
  - the root as learning left it is kept in `state/<label>/after-learn`.
- **Run safety:**
  - `--max-retries 0`: a retry would rerun the task on the shared root.
  - A failed conversation stops the run instead of being logged as a 0.
  - A finished τ run is read back on resume.
  - The model, effort, arm, tasks and seed are pinned in `state/<label>/run.json`, and a resume with other values is
    refused.

### Exo + Code: self-editing the harness

Exo + Code follows the paper's partition (§4.1): everything above the protected boundary is editable policy; the
mechanism is not.

| Layer             | What                                                                                       | Here                                                                                                                                                                               |
| ----------------- | ------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Policy (editable) | prompts, tools, context assembly, compaction, model calls                                  | `tau_tools/tau-harness.ts`, EXO's `harness.ts`, `tools/`, `profiles/`, `prompts/`, `exoharness/typescript/{harness,model-runtime}`, `tsconfig.json` (`EDITABLE` in `exo_agent.py`) |
| Mechanism (fixed) | history, memory and skill storage, secrets, sandbox API; the process that loads the policy | the `exo` binary and the `runner.ts` it starts from the repository                                                                                                                 |
| Guardian (fixed)  | activates a candidate only if it passes                                                    | `tau_tools/guardian.ts`                                                                                                                                                            |

```
 sandbox (Docker, no network, 2 vCPU / 1 GiB)          host: root/harness/
 /workspace/exo           (rw) ─────────────────────── work       EXO edits here with sandbox_shell
 /workspace/exo-versions  (ro) ─────────────────────── versions/  initial + every activated version
 rebuild_and_restart_exo ──> guardian.ts
      load work (its own tsconfig, so @exo/* load the edited copy) in a separate process, 60 s, 512 MB
        ok   -> work replaces active and is kept as versions/<id>; runs from the next turn
        fail -> active unchanged, error returned to EXO
 rollback = copy a version into /workspace/exo, activate it through the same guardian (paper §4.2)
 base = as shipped; audit_harness() diffs active vs base after every learning task
```

- The guardian checks that the harness loads: TypeScript compiles, imports resolve, a harness is exported. Like
  EXO's own guardian, it does not type-check.
- Added lines that reach processes, files, network, environment or our paths (`RISKY_HARNESS`) stop the run, like
  the created-tool audit.
- `active` is a link to `versions/<id>`, switched with one rename, and sources containing symbolic links are
  rejected.

## Limitations

- **One trial per task.** Differences of a few tasks are within noise.
- **One customer simulator** (GPT 5.4, low effort). The τ leaderboard uses GPT-5.2.
- **The Haiku EXO runs predate the parallel tool-call fix.** They have not been rerun.
- **EXO's `eval/harbor` runner** calls CLI flags the current CLI no longer has, so this folder follows the current
  CLI, with Markdown agent specs.

## License

Part of EXO, under its MIT licence (`LICENSE` at the repository root). τ-bench is MIT licensed by its authors.
