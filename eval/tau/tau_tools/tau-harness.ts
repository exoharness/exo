// EXO's own harness (examples/self-improving-agent/harness.ts: its turn loop and tools, unchanged) plus τ's agent
// tools, registered under their own names. Every τ tool has the same handler, which forwards {name, arguments} to the
// bridge in exo_agent.py; τ runs the tool and its result comes back as the tool result. No banking logic lives here.
//
// Starting prompt: τ's own basic prompt, the one every τ agent gets (τ's agent instructions and the domain policy;
// it is the agent spec's body), plus only the parts of EXO's prompt that explain its learning tools, in EXO's words
// (memory and todos; skills, use-only for Control; the tool-creation note EXO adds when tool creation is on). EXO's
// personal-assistant prompt (identity, chat adapters, scheduling, snapshots, self-maintenance, web access, the self
// map) is left out: it was written for an assistant running a computer, and the EXO arms should start where τ's
// plain agent starts.
//
// TAU_BRIDGE_URL (set by exo_agent.py) is where the bridge listens; it also serves the tool list.
//
// One deviation from EXO as shipped, disclosed in the README: τ tool results reach the model verbatim. EXO compacts
// every tool result over 8,000 characters to a 4,000-character preview, with the full text saved as an artifact
// that none of its tools can read; most τ knowledge-base searches are longer than that, so EXO would see about 3 of
// 10 hits. τ results therefore skip EXO's compaction and reach the model exactly as they reach τ's plain agent.
// EXO's own tools keep its compaction.

import {
  defineHarness,
  skillsInstruction,
  type HarnessToolRegistry,
  type JsonObject,
  type JsonValue,
  type Message,
  type ToolResult,
  type TurnContext,
} from "@exo/harness";
import {
  basicHarnessInstructions,
  runResponsesHarnessTurn,
} from "@exo/model-runtime/turn-loop";

import { registerExoTools } from "../../../examples/self-improving-agent/harness";
import { memoryInstruction } from "../../../examples/self-improving-agent/tools/memory-tools";
import { todoInstruction } from "../../../examples/self-improving-agent/tools/todo-tools";

// From EXO's harness prompt (examples/self-improving-agent/harness.ts), verbatim: the sections for the learning
// tools the arms keep. One sentence is dropped from Skills (fetching published skills with shell: the sandbox has no
// network, and `shell` here is τ's knowledge base).
const MEMORY_AND_TODOS = `## Memory
When the user shares a durable preference or fact about themselves ("remember that ..."), save it with the remember tool; remove stale entries with forget. Saved memory persists across all conversations and is shown back to you each turn in a durable-memory block.

## Todos
For any task with three or more steps, call todowrite first, then track your plan with it: rewrite the full list each call, keep one item in_progress, and mark items completed only after verifying them. The current list is shown back to you each turn.`;
// The Exo + Code arm only: EXO's own self-maintenance instructions (examples/self-improving-agent/harness.ts), with
// the paths of this setup and without the scheduler and adapter services it restarts there, which do not run here.
const SELF_EDIT = `Your own source tree is mounted in the sandbox at /workspace/exo. Start with /workspace/exo/SELF.md when you need to inspect or modify Exo itself. Use rebuild_and_restart_exo to validate, build, and activate Exo changes, and include a short reason describing the change.

## Self-maintenance (guardian)
Use rebuild_and_restart_exo after changing Exo itself. It validates the change, activates it from your next turn, and durably records its outcome. Always pass reason as a short free-text note naming the change being activated so the update id is self-describing later.`;
// The Control arm's skills section, verbatim from EXO's memory-only profile (sre-gym branch, exo/harness.ts).
const SKILL_USE = `## Skills
You have durable skills in the standard agent-skills format: list them with list_skills, load one with use_skill before performing a matching task, and read bundled files with read_skill_file as needed. Installed skill names and descriptions are shown to you each turn. This profile does not install or remove skills.`;
const SKILLS = `## Skills
You also support durable skills in the standard agent-skills format (SKILL.md with name and description frontmatter plus markdown instructions, optionally bundling text files): install one with install_skill when the user shares a skill or asks you to learn a reusable procedure, list them with list_skills, load one with use_skill before performing a matching task, and remove one with uninstall_skill. Installed skill names and descriptions are shown to you each turn.`;

// τ's tools keep their τ names: τ's policy refers to them by name (its knowledge-base section is headed `shell`).
// EXO's own sandbox shell would clash, so it is shown as `sandbox_shell`; its handler always runs EXO's shell, so
// the name the model sees does not change what runs. A sandbox command that has not finished in
// SANDBOX_SHELL_TIMEOUT_MS gets a timeout result, so a runaway command (for example a recursive grep from /) cannot
// hang the turn; the command itself may keep running in the sandbox.
const EXO_RENAMES: Record<string, string> = { shell: "sandbox_shell" };
const SANDBOX_SHELL_TIMEOUT_MS = Number(
  process.env.SANDBOX_SHELL_TIMEOUT_MS ?? 120_000,
);

// EXO tools left out on τ, for both arms. Web access gives no benefit on the benchmark and could reach public τ
// material (the sandbox also has no network: exo_agent.py sends every turn with a disabled egress policy).
// EXO's rebuild_and_restart_exo acts on the host (rebuilds EXO, restarts services); the Exo + Code arm gets our own
// version instead (guardian.ts). Scheduled tasks and sandbox snapshots have no use in a τ conversation and leave
// Docker containers and images behind.
const LEFT_OUT = new Set([
  "web_search",
  "web_fetch",
  "rebuild_and_restart_exo",
  "schedule_sandbox_task",
  "list_scheduled_tasks",
  "cancel_scheduled_task",
  "delete_scheduled_task",
  "snapshot_sandbox",
  "rewind_sandbox",
  "list_sandbox_snapshots",
]);

// The Control arm (TAU_EXO_ARM=control) is EXO's own control for its SREGym evaluation, the memory-only profile (sre-gym
// branch, exo/profiles/memory-only.ts): "the practical profile minus every way to change Exo's own policy: no tool
// installation, no skill installation, no rebuild. Memory stays writable, and already-installed skills stay usable."
// It keeps inspection (inspect_tools, list_conversation_events) and skill use. Exo + Code (TAU_EXO_ARM=exo-code) is
// full EXO plus editing its own harness source (guardian.ts).
const POLICY_EDITING = [
  "manage_tool",
  "install_agent_tool",
  "uninstall_agent_tool",
  "install_skill",
  "uninstall_skill",
];

function leftOut(): Set<string> {
  const arm = process.env.TAU_EXO_ARM;
  if (arm !== "exo" && arm !== "control" && arm !== "exo-code") {
    throw new Error(
      `TAU_EXO_ARM must be exo, control or exo-code, got ${JSON.stringify(arm)}`,
    );
  }
  return arm === "control"
    ? new Set([...LEFT_OUT, ...POLICY_EDITING])
    : LEFT_OUT;
}

interface TauTool {
  name: string;
  description: string;
  parameters: JsonObject;
}

export default defineHarness({
  nativeToolApprovals: true,
  async runTurn(context) {
    await runResponsesHarnessTurn(context, {
      instructions: tauInstructions,
      registerTools: registerTauTools,
    });
  },
});

// τ's basic prompt (the spec body), EXO's tool-creation note when it is on (basicHarnessInstructions adds it), the
// learning-tool sections for this arm, then EXO's per-turn blocks: saved memory, the todo list, installed skills.
async function tauInstructions(context: TurnContext): Promise<Message[]> {
  const full = process.env.TAU_EXO_ARM !== "control";
  const instructions: Message[] = [
    ...basicHarnessInstructions(context),
    {
      role: "developer",
      content: `${MEMORY_AND_TODOS}\n\n${full ? SKILLS : SKILL_USE}`,
    },
  ];
  if (process.env.TAU_EXO_ARM === "exo-code")
    instructions.push({ role: "developer", content: SELF_EDIT });
  // The task brief EXO's SREGym runner puts at the end of every task prompt, adapted to τ by exo_agent.py, which
  // owns its text ($TAU_TASK_BRIEF).
  if (process.env.TAU_TASK_BRIEF)
    instructions.push({
      role: "developer",
      content: process.env.TAU_TASK_BRIEF,
    });
  for (const block of [
    await memoryInstruction(context),
    await todoInstruction(context),
    await skillsInstruction(context),
  ]) {
    if (block !== null) instructions.push(block);
  }
  return instructions;
}

async function registerTauTools(
  tools: HarnessToolRegistry,
  context: TurnContext,
): Promise<void> {
  await registerExoTools(adapting(tools, leftOut()), context);
  if (process.env.TAU_EXO_ARM === "exo-code") {
    // The guardian is loaded from outside the editable tree ($TAU_GUARDIAN_MODULE, set by exo_agent.py).
    const { guardianTool } = (await import(
      process.env.TAU_GUARDIAN_MODULE ?? ""
    )) as typeof import("./guardian");
    tools.register(guardianTool());
  }
  const { tools: tauTools } = (await bridge("/tools")) as unknown as {
    tools: TauTool[];
  };
  passThroughResults(tools, new Set(tauTools.map((tool) => tool.name)));
  for (const tool of tauTools) {
    const name = tool.name;
    tools.register({
      source: "library",
      definition: {
        name,
        description: tool.description,
        parameters: strict(tool.parameters),
      },
      handler: {
        async execute(args: JsonObject): Promise<ToolResult> {
          const { result } = (await bridge("/call", {
            name: tool.name,
            arguments: withoutNulls(args),
          })) as { result: string };
          return result;
        },
      },
    });
  }
}

// τ results skip EXO's compaction (see the header). The registry compacts every result in its normalizeToolResult
// method, which this registry instance overrides for τ tools only; everything else goes through EXO's own method.
type Normalize = (
  call: unknown,
  tool: { definition: { name: string } } | null,
  result: ToolResult,
) => Promise<ToolResult>;

function passThroughResults(
  registry: HarnessToolRegistry,
  names: Set<string>,
): void {
  const target = registry as unknown as { normalizeToolResult: Normalize };
  if (typeof target.normalizeToolResult !== "function") {
    throw new Error(
      "EXO's tool registry no longer has normalizeToolResult; recheck the τ result pass-through",
    );
  }
  const compact = target.normalizeToolResult.bind(registry);
  target.normalizeToolResult = async (call, tool, result) =>
    tool !== null && names.has(tool.definition.name)
      ? result
      : compact(call, tool, result);
}

// The registry has no way to remove or rename a tool, so EXO's registration gets a view of it whose register()
// skips `names` and renames EXO_RENAMES (with the sandbox time limit); every other method is the real registry's.
type ToolInstance = Parameters<HarnessToolRegistry["register"]>[0];

function adapting(
  registry: HarnessToolRegistry,
  names: Set<string>,
): HarnessToolRegistry {
  return new Proxy(registry, {
    get(target, property) {
      if (property === "register") {
        return (tool: ToolInstance) => {
          if (names.has(tool.definition.name)) return target;
          const renamed = EXO_RENAMES[tool.definition.name];
          return target.register(
            renamed === undefined ? tool : sandboxShell(tool, renamed),
          );
        };
      }
      const value = Reflect.get(target, property, target);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
}

function sandboxShell(tool: ToolInstance, name: string): ToolInstance {
  return {
    ...tool,
    definition: {
      ...tool.definition,
      name,
      description: `${tool.definition.description} Runs in your own sandbox (an isolated Linux container without network); it is not the bank's knowledge base.`,
    },
    handler: {
      execute(args, execution) {
        let timer: ReturnType<typeof setTimeout> | undefined;
        const limit = new Promise<ToolResult>((resolve) => {
          timer = setTimeout(
            () =>
              resolve({
                ok: false,
                error: `command did not finish within ${SANDBOX_SHELL_TIMEOUT_MS / 1000} s`,
              }),
            SANDBOX_SHELL_TIMEOUT_MS,
          );
        });
        return Promise.race([
          tool.handler.execute(args, execution),
          limit,
        ]).finally(() => clearTimeout(timer));
      },
    },
  };
}

// EXO's model API runs in strict mode: every property must be listed as required, and an optional one is
// written as "its type or null". τ's schemas mark some arguments optional, so convert them.
function strict(schema: JsonObject): JsonObject {
  if (schema.type === "array" && isObject(schema.items)) {
    return { ...schema, items: strict(schema.items) };
  }
  if (schema.type !== "object" || !isObject(schema.properties)) {
    return schema;
  }
  const required = new Set((schema.required as string[] | undefined) ?? []);
  const properties: JsonObject = {};
  for (const [key, value] of Object.entries(schema.properties)) {
    const converted = isObject(value) ? strict(value) : value;
    properties[key] = required.has(key) ? converted : nullable(converted);
  }
  return {
    ...schema,
    properties,
    required: Object.keys(properties),
    additionalProperties: false,
  };
}

function nullable(schema: JsonValue): JsonValue {
  if (!isObject(schema)) return schema;
  if (typeof schema.type === "string")
    return { ...schema, type: [schema.type, "null"] };
  if (Array.isArray(schema.type))
    return { ...schema, type: [...schema.type, "null"] };
  return { anyOf: [schema, { type: "null" }] };
}

// The model sends null for an optional argument it leaves out; τ expects it absent.
function withoutNulls(args: JsonObject): JsonObject {
  return Object.fromEntries(
    Object.entries(args).filter(([, value]) => value !== null),
  );
}

function isObject(value: unknown): value is JsonObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

async function bridge(path: string, body?: JsonObject): Promise<JsonValue> {
  const url = process.env.TAU_BRIDGE_URL;
  if (!url)
    throw new Error(
      "TAU_BRIDGE_URL is not set; this harness runs only under exo_agent.py",
    );
  const response = await fetch(
    `${url}${path}`,
    body === undefined
      ? {}
      : {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify(body),
        },
  );
  if (!response.ok)
    throw new Error(
      `τ bridge ${path}: HTTP ${response.status} ${await response.text()}`,
    );
  return (await response.json()) as JsonValue;
}
