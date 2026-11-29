# Exo Self Map

This file helps Exo inspect and maintain its own code. The harness source is mounted in the sandbox at:

```text
/workspace/exo
```

Use this map before changing Exo itself.

## Important Paths

- `eval/tau/tau_tools/tau-harness.ts`: assembles Exo's prompt (instructions) and tool registry for these conversations,
  including the bank's tools, whose calls are forwarded to the bank and whose results come back unchanged.
- `examples/self-improving-agent/harness.ts`: Exo's own tools (`registerExoTools`).
- `examples/self-improving-agent/tools/`: tool definitions (memory, todos, sandbox, introspection, ...).
- `examples/self-improving-agent/profiles/`, `prompts/`: Exo's profiles and prompt files.
- `exoharness/typescript/model-runtime/`: the model turn loop (`@exo/model-runtime/...`): model calls,
  context assembly, compaction.
- `exoharness/typescript/harness/`: the harness library (`@exo/harness`): tool registry, built-in tools.
  `runner.ts` there is not used: the process that loads the harness is started by Exo's protected core.
- `tsconfig.json`: maps the `@exo/*` imports to the files above.

Not editable: Exo's core (conversation history, memory and skill storage, credentials, the sandbox) and the
guardian that activates changes.

## Activating Changes

Edit files under `/workspace/exo`, then call `rebuild_and_restart_exo` with a short reason. It loads the changed
harness in a separate process; if it loads, it runs from your next turn, and if not, the running harness is
unchanged and you get the error. The harness runs outside the sandbox.

Every activated version is kept, read-only, at `/workspace/exo-versions/<update id>`; `initial` is the harness you
started with. To roll back, copy a version back into `/workspace/exo` and activate it the same way.
