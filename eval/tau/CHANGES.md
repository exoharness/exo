# EXO on τ: every fix and change

A log of every change made to run EXO on τ³ banking, newest first, and why. The README describes the setup as it
stands. Each entry is tagged:

- **plumbing:** fixes the environment or wiring;
- **method:** how EXO is run or measured;
- **safety:** protects the laptop or the host;
- **decision:** a choice made by the study's owner.

EXO's own code is never edited. Until 2026-11-28 this work lived in its own repository with EXO as a submodule
(`upstream/`, commit `e1e5669`); older entries use those paths.

## 2026-11-28: moved into the EXO repository as `eval/tau` (plumbing)

- EXO is now the repository this folder lives in, not a submodule: `exo_agent.py` finds it at `../..` (`REPO`), the
  binary at `target/debug/exo`, and EXO's created-tool store at `.exo`. `setup.sh` builds EXO from the repository
  root.
- Exo + Code's editable copy now mirrors the repository's layout (`eval/tau/tau_tools/...`, `examples/...`,
  `exoharness/...`, `tsconfig.json` at its top), so the harness's relative imports (`../../../examples/...`) resolve
  the same way in the repository and in the copy. `SELF.md`, the map EXO reads of its own code, lists the new paths;
  nothing else in what EXO sees changed.
- Based on EXO `961f6bb`, one commit after the `e1e5669` the published runs used; that commit adds only live
  resource growth for Firecracker sandboxes, off by default (these runs use Docker).

## 2026-11-28: made self-contained for public release (plumbing)

- The scripts no longer reach into sibling folders of a private workspace. τ is cloned by `setup.sh` at v1.0.1 into
  `./tau2-bench` (`$TAU_DIR` overrides it). The task split is shipped as data (`data/train61.txt`,
  `data/heldout36.txt`; `data/SPLIT.md`). The sandbox runtime for τ's shell tool is pinned in `package.json`.
- `report_exo.py` computes case types and closeness from τ's public task file, and takes baselines as
  `--baseline NAME=RUN` instead of fixed run names. Rerunning it on the saved runs reproduces the saved reports, up
  to floating-point summation order.
- The customer simulator can be overridden (`TAU_USER_LLM`, `TAU_USER_LLM_ARGS`). The default is unchanged.
- Code comments refer to τ's plain-agent baseline runs only; other harnesses are not compared. `results/` holds the reports and
  per-task outcomes behind the README tables.

## Status (2026-11-20)

- **Done:** Exo + Code on Opus 5.5 at medium effort, under EXO's SREGym protocol (`exocode-opus55-med-s300`):
  22/36 (61.1% pass^1) held-out, learning 29/61, $81.02 all in, one activated harness edit. See README Results.
- **Earlier results:** both Haiku EXO runs (`exo-s300-p1`, `exo-skill-s300-p1`) predate the parallel-tool-call fix and the
  SREGym protocol. They understate EXO and are kept as history, not as results.
- **Baseline:** plain Opus 5.5 (medium effort, GPT 5.4 customer) scored 19/36 (52.8% pass^1) on the held-out
  tasks (`results/per_task.csv`, column `plain_opus55`).

## 2026-11-20

### Run-safety fixes from an independent review (safety, plumbing)

| #   | Problem                                                                                                                                        | Fix                                                                                                       | Where                                                     |
| --- | ---------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- | --------------------------------------------------------- |
| 1   | τ retried a failed conversation up to 3 times on the shared agent, keeping what the failed attempts changed, then logged a normal reward-0 row | `--max-retries 0`; an infrastructure error or empty conversation stops the run                            | `train_exo.run_task`, `checked`                           |
| 2   | A reflection turn past 900 s crashed the run and left `exo` running; on resume τ waited at a hidden "resume? (y/n)" prompt                     | The turn is killed and recorded as timed out; a finished τ run is read back on resume, not rerun          | `train_exo.send_feedback`, `run_task`                     |
| 3   | `test --model` defaulted to Haiku, so an Opus run's test costs would be priced about 5× too low                                                | The model is pinned per run                                                                               | `train_exo.settings`, `state/<label>/run.json`            |
| 4   | Effort came from an environment variable that could differ between steps                                                                       | `--effort` is required, pinned, applied in every process and recorded on every ledger row                 | same                                                      |
| 5   | Sandboxes left over from other runs could trip the resource check mid-run                                                                      | `test` removes the label's sandboxes at the end; stale ones removed before launch                         | `train_exo.remove_sandboxes`                              |
| 6   | `test` could start before the learn phase finished                                                                                             | Refuses until the learn ledger is complete                                                                | `train_exo.test`                                          |
| 7   | A crash during activation could leave no running harness, and a symlink in the source could reach host files                                   | `active` is a link to `versions/<id>`, switched with one rename; sources with symbolic links are rejected | `tau_tools/guardian.ts`, `exo_agent.setup_harness_source` |

Validated:

- **Unit tests:** pass.
- **Self-edit dry run (free):** activate, reject, roll back and carry into a test copy all work. A planted `~/.aws`
  link was rejected.
- **Mismatch refusals:** a different effort or model is refused.
- **Real end-to-end mini-run** (`validate-haiku`, 2 learn + 2 test tasks, $0.19).

### EXO's SREGym protocol adopted (method)

Source: the authors' SREGym runner, branch `sre-gym`, commit `c8d77c5e` (`eval/sregym/eval.py`, `README.md`,
`exo/profiles/memory-only.ts`). Their method is followed with only the domain words changed (incident → customer
conversation).

1. **Task brief on every task.** The runner's `SELF_MODIFICATION_BRIEF` (Control: `MEMORY_ONLY_BRIEF`), word for word,
   sent as a developer message on every turn (`exo_agent.TASK_BRIEF`). It tells EXO it may change its code, tools,
   skills and memory, that what it builds persists, where its per-call `cost_usd` is, and that correctness comes first.
2. **Reflection after each learning task.** The runner's light prompt, then the grades as JSON: reward, database match,
   and every expected action with who made it and whether it was made (`train_exo.REFLECTION_*`, `grades`).
   - It replaces our earlier "Reflect on what to do differently with future customers." and the Exo + Skill nudge.
   - Not matched: the runner leaves the cluster up for inspection; τ cannot, so the prompt says the customer has left.
3. **Control = EXO's memory-only profile.** Memory, todos, inspection tools and use of skills; no skill or tool
   installation and no rebuild (`tau-harness.ts` `POLICY_EDITING`, `SKILL_USE`). Our earlier Control also removed
   inspection and skill use, so it was stricter than theirs.
4. **Test phase continues the same agent.** `train_exo.py test` runs the held-out tasks in order on the same root with no
   reflection, so the agent can still change itself. The root as learning left it is kept in
   `state/<label>/after-learn`. This replaces the frozen per-trial copies.
5. **Not adopted (decision): EXO's full starting prompt** (personal-assistant persona, adapters, scheduling, web). The arms
   keep τ's own agent prompt plus EXO's memory, todo and skills sections.

The report (`report_exo.py`) reads the test-phase ledger and counts only learn-phase threads as training cost.

### Prompt check in the usage log (method)

The shim logs, on the first request of each conversation and of each reflection turn:

- the tools offered;
- whether the self-edit, skills and task-brief instructions were present;
- the effort and the one-call setting.

It proves what each arm was actually given (`bedrock_shim.record`, `prompt_check`).

### Parallel tool calls shown as failed (plumbing, a bug in EXO)

- **The bug:** EXO stores each tool call of one model response as its own assistant message, and its history rebuild
  (`crates/executor/src/message_history.rs`) marks every call followed by another assistant message as "tool
  execution did not complete before the previous turn ended". So with parallel calls, every call but the last
  reached the model as a failure although it ran.
- **The harm:** the model repeated actions (froze a card twice, got "already frozen") and saved memory notes about
  "timeouts".
- **How often:** 283 of 1,533 tool calls (18.5%) in `exo-s300-p1`; 458 of 1,902 (24.1%) in `exo-skill-s300-p1`.
- **Proof:** reproduced for free with a scripted model making two calls in one response.
- **Fix:** the shim sets `tool_choice.disable_parallel_tool_use`. Bedrock honours it (Opus 5.5 froze one card
  instead of three). `EXO_PARALLEL_TOOLS=1` turns it off.
- **Not affected:** τ's plain agent uses τ's own loop.

### Effort, pricing and model selection (plumbing)

- **Effort:** the shim adds `output_config.effort`, exactly what τ's plain agent sends through LiteLLM (checked).
  Opus thinking tokens are logged per call.
- **Pricing:** follows the model (`bedrock/<id>` in LiteLLM) instead of being fixed to Haiku. Opus 5.5 is 40× Haiku
  per token. Report rows are priced per logged model.
- **Models:** `MODEL_IDS` now include Opus 5.5 and Sonnet 5.5. `train_exo.py --model` selects one.
- **Customer:** the plain baselines are run with the same GPT 5.4 customer as EXO (`--user-llm`).

### Opus smoke runs (method)

| Run                                      | Tasks       | What it showed                                                                                                                               | Cost        |
| ---------------------------------------- | ----------- | -------------------------------------------------------------------------------------------------------------------------------------------- | ----------- |
| `exocode-opus55-med-s300-p1.stopped`     | first of 61 | Stopped by hand before task 1 finished. Its sandbox did have both mounts attached                                                            | $0.29       |
| `exocode-opus55-med-smoke5.parallel-bug` | 3 of 5      | Stopped after finding the parallel-call bug; all 3 tasks scored 0                                                                            | ~$5         |
| `exocode-opus55-med-smoke5b`             | 5           | Fix confirmed (0 calls shown as failed). 1/5 passed; 4 skills, 5 memory notes, skills reused 3 times; no harness edits; nothing left running | $7.21 agent |

Both smoke runs used our earlier feedback and nudge, before the SREGym protocol.

### Exo + Code arm: EXO edits its own harness (method, safety)

Built to match the paper's partition (§4.1): the policy is editable, the mechanism is fixed.

- **Editable copy per root** under `root/harness/`:
  - **What's in it:** our harness, EXO's example harness (tools, profiles, prompts), EXO's TypeScript harness
    library and turn loop, and a `tsconfig` so `@exo/*` imports load the copy (`TSX_TSCONFIG_PATH`).
  - **base:** as shipped, kept for the audit.
  - **work:** mounted read-write in the sandbox at `/workspace/exo`.
  - **versions/:** every activated version, mounted read-only at `/workspace/exo-versions`.
  - **active:** a link to the running version.
- **Guardian** (`tau_tools/guardian.ts`, outside the editable tree), standing in for EXO's `rebuild_and_restart_exo`:
  - It loads the edited harness in a separate process, capped at 60 s and 512 MB.
  - Only if that succeeds does it activate the edit, which runs from the next turn.
  - Every request is recorded in `updates/<id>.json`.
  - Rollback copies an older version into `work` and activates it through the same guardian.
- **Prompt:** EXO's own self-maintenance lines, with paths adapted. `SELF.md` is a layout-only self map in EXO's style.
- **Audit:** `audit_harness` diffs `active` against `base` after every training task. Added lines that reach processes,
  files, network, environment or our paths stop training.
- **Fixed during review against the paper:**
  - the TypeScript library and turn loop were made editable (first version locked them);
  - versioned rollback was added;
  - `profiles/` was added (`harness.ts` imports it).
- **Verified free:**
  - an edit to the turn loop reaches the next prompt;
  - a syntax error is rejected;
  - rollback works;
  - a test copy carries the edit;
  - the mechanism mount is read-only.

### Laptop safety (safety)

- Every sandbox is capped at 2 vCPU and 1 GiB through a thread environment, for all arms. The cap was confirmed inside the
  container.
- `check_resources()` runs before every trial and training task. It stops on:
  - less than 4 GB free disk;
  - more than 2 EXO sandboxes running;
  - more than 1 EXO harness process running.
- Trial and freeze copies are APFS clones: a test trial copy went from about 50 MB to near zero extra disk.
- The Rust build cache in `upstream/target/debug` (5.3 GB) was removed, keeping the `exo` binary.

### Smaller fixes (plumbing)

- **First test launch:** zsh passed the 36 task ids as one string, so no trial ran and nothing was spent. The command
  was rerun with the ids split.
- **Test trial copies:** they inherited the training usage log, which inflated per-trial token counts. τ's costs and
  the scores were unaffected. Trial copies now start without it.

### Measurement (method)

`report_exo.py` computes the paper's metrics from files on disk, with no model calls:

- **Held-out, per trial:** pass^1, input/output tokens, cached share, model calls, time, agent and customer cost, cost
  per passed task.
- **Training curve:** in blocks of 10 tasks.
- **Total cost including learning.**
- **Transfer distance:** each held-out task's case type and its closest training task, by `make_mid_split.py`'s measure.

## 2026-11-19

### Exo + Skill nudge (decision, later superseded)

After EXO saved nothing in 61 tasks, we added a separate arm whose feedback added: "Each future customer starts a
new conversation that does not include this one; only what you save with your memory, skills or tools carries over."
It was replaced on 2026-11-20 by the paper's own task brief and reflection prompt.

### Training loop (method)

- **Order:** tasks in a seed-fixed order on one shared root, a fresh conversation per task.
- **Feedback after each task:** reward, database match, and expected actions labelled agent's or customer's.
  - The customer label was added after the first training smoke run, where feedback listed a customer-side action as
    if it were EXO's.
  - A persistence hint was removed to avoid biasing what EXO saves.
- **Ledger:** one row per task; reruns resume.

### Control arm (decision, later superseded)

- **First version:** sandbox shell, todos and memory, as the paper's Control is described. `inspect_tools` was removed
  after it answered "installed: []" and Haiku concluded the bank had no account-opening tool (Control v1: 5/10; v2: 6/10).
- **Replaced** on 2026-11-20 by EXO's memory-only profile.

### Customer simulator (decision)

GPT 5.4 on Bedrock at low effort. GPT-5.2, used by the earlier baselines, is not on Bedrock. Comparisons with those
baselines are indicative.

### Starting prompt (decision)

τ's own agent prompt (the agent spec's body) plus EXO's memory, todo and skills sections, in EXO's words. EXO's
personal-assistant prompt was dropped after the first smoke run scored 5/10 against plain Haiku's 7–8.

### Integration (plumbing)

- **How EXO plugs in:** as a τ agent class (`exo_agent.ExoTauAgent`, registered by `run_tau_exo.py`), not through τ's
  Gym route, which lacks the retrieval config and leaks the task.
- **Bridge:** a local HTTP bridge carries EXO's τ tool calls to τ and the results back. τ's tools keep their τ names
  (τ's policy refers to them by name).
- **Shell clash:** EXO's own shell is renamed `sandbox_shell`, with a 120 s limit. Before that, the model called EXO's
  shell for knowledge-base searches, and `grep -r .` from `/` hung the turn.
- **No truncation:** τ tool results skip EXO's 8,000-character compaction, which would have cut most knowledge-base
  searches to about 3 of 10 hits.
- **Tools left out for all arms:** web search and fetch, scheduling, snapshots, and EXO's own rebuild (host-side, or
  useless on τ).
- **Bedrock:** through a local shim (`bedrock_shim.py`, Anthropic Messages API → Bedrock), since EXO has no Bedrock
  support.
  - Prompt caching marks three cache points: the last tool, the system prompt and the latest message.
  - Results: 93–99% cache reads.
- **Built-in protections:**
  - one trial at a time (lock, `--max-concurrency 1`);
  - each turn runs in its own process group, killed on stop;
  - EXO's processes get a minimal environment with no AWS or OpenAI keys;
  - created tools live in a per-root store and are audited after each task;
  - every reply carries token usage and cost, priced with LiteLLM's table;
  - EXO failures raise like model errors.
- **Wiring fixes found on the way:**
  - the vault secret needs `--allow-origin`;
  - the shim token was not passed to EXO's environment;
  - EXO's event format is `{"events": [...]}`, read from the latest `turn_ended`;
  - pricing uses `cost_per_token`;
  - a reward of `0.0` was being read as missing.
- **Build:** Rust 1.95 was installed alongside 1.93, which was too old. Agents are defined as Markdown specs because
  the Harbor runner's CLI flags were out of date.

## Open

- **gpt-6.1-sol on Bedrock** (the study's choice). EXO sends it through Chat Completions, which Bedrock rejects for tools
  combined with effort. It needs a Chat Completions → Responses translation in the shim, which drops reasoning items
  between calls. `gpt-5.6-sol` (the paper's model) would work through a pass-through.
- **Haiku EXO runs:** need rerunning under the current protocol before drawing conclusions.
