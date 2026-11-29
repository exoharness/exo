// The guardian for the Exo + Code arm (TAU_EXO_ARM=exo-code): our version of EXO's rebuild_and_restart_exo.
// It lives outside the source tree EXO can edit, as EXO's guardian lives outside its policy.
//
// EXO edits the working copy of its harness source, mounted read-write in its sandbox at /workspace/exo
// ($TAU_HARNESS_DIR/work on the host). What runs is the active copy ($TAU_HARNESS_DIR/active). EXO's own guardian
// rebuilds EXO and switches to the new build only if the build succeeds; here the build check is loading the edited
// harness in a separate Node process (TypeScript compiled by tsx, every import resolved, a harness exported), with a
// time limit and a memory cap; a source containing symbolic links is rejected. On success the working copy is kept
// as $TAU_HARNESS_DIR/versions/<id> and the `active` link points at it, so the change runs from EXO's next turn
// (every turn starts a new harness process). Versions are mounted
// read-only at /workspace/exo-versions; versions/initial is the starting harness). Rollback, as in the paper, goes
// through the same guardian: EXO copies an earlier version into /workspace/exo and activates it. On failure nothing
// changes and EXO gets the error. Every request is recorded in $TAU_HARNESS_DIR/updates/<id>.json.

import { spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import {
  cpSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  renameSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

import type { JsonObject, ToolInstance, ToolResult } from "@exo/harness";

const CHECK_TIMEOUT_MS = 60_000;
const CHECK_MEMORY_MB = 512;
const ENTRY = join("eval", "tau", "tau_tools", "tau-harness.ts");

export function guardianTool(): ToolInstance {
  return {
    source: "built_in",
    definition: {
      name: "rebuild_and_restart_exo",
      description:
        "Validate the harness source you changed under /workspace/exo and activate it. The changed harness is loaded in a separate process; if it loads, it replaces the running harness from your next turn, and if not, nothing changes and you get the error. Pass reason as a short free-text note naming the change being activated. Every request is recorded with its outcome.",
      parameters: {
        type: "object",
        additionalProperties: false,
        properties: {
          reason: {
            type: ["string", "null"],
            description:
              "Short free-text note describing the change being activated.",
          },
        },
        required: ["reason"],
      },
    },
    handler: {
      execute(args: JsonObject): Promise<ToolResult> {
        return Promise.resolve(
          activate(typeof args.reason === "string" ? args.reason.trim() : null),
        );
      },
    },
  };
}

function activate(reason: string | null): ToolResult {
  const dir = process.env.TAU_HARNESS_DIR;
  if (!dir) return { ok: false, error: "TAU_HARNESS_DIR is not set" };
  const work = join(dir, "work");
  const id = randomUUID();
  const record = { id, reason, requestedAt: new Date().toISOString() };
  const links = symlinks(work);
  if (links.length > 0) {
    // The harness runs on the host, so a link in the source could reach host files the sandbox cannot see.
    const error = `symbolic links are not allowed in the harness source: ${links.join(", ")}`;
    save(dir, { ...record, status: "rejected", error });
    return {
      ok: false,
      updateId: id,
      error: `validation failed; the running harness is unchanged:\n${error}`,
    };
  }
  const check = spawnSync(
    process.execPath,
    [
      `--max-old-space-size=${CHECK_MEMORY_MB}`,
      "--import",
      "tsx",
      "--input-type=module",
      "-e",
      // EXO's runner takes the default (or `harness`) export; importing .ts from plain ESM nests it one level.
      `const m = await import(${JSON.stringify(pathToFileURL(join(work, ENTRY)).href)});
       const h = [m.default, m.default?.default, m.harness].find((x) => typeof x?.runTurn === "function");
       if (!h) throw new Error("${ENTRY} must export a harness with an async runTurn(context) method");`,
    ],
    {
      cwd: process.cwd(),
      env: { ...process.env, TSX_TSCONFIG_PATH: join(work, "tsconfig.json") },
      timeout: CHECK_TIMEOUT_MS,
      encoding: "utf8",
    },
  );
  const error =
    check.error?.message ??
    (check.status === 0
      ? null
      : `${check.stderr || check.stdout}`.trim().slice(-2000) ||
        `exit ${check.status}`);
  if (error !== null) {
    save(dir, { ...record, status: "rejected", error });
    return {
      ok: false,
      updateId: id,
      error: `validation failed; the running harness is unchanged:\n${error}`,
    };
  }
  replaceActive(dir, id);
  save(dir, {
    ...record,
    status: "activated",
    version: `/workspace/exo-versions/${id}`,
  });
  return {
    ok: true,
    updateId: id,
    status: `activated: the changed harness runs from your next turn; kept as /workspace/exo-versions/${id}`,
  };
}

// Copy work to versions/<id>, then point the `active` link at it with one rename (atomic for a link), so a crash at
// any point leaves the previous harness running. node_modules is a link to EXO's installed packages, made again.
function replaceActive(dir: string, id: string): void {
  const version = join(dir, "versions", id);
  cpSync(join(dir, "work"), version, {
    recursive: true,
    filter: (source) => !source.split(/[\\/]/).includes("node_modules"),
  });
  symlinkSync(
    join(process.cwd(), "node_modules"),
    join(version, "node_modules"),
  );
  const next = join(dir, `active-${process.pid}`);
  rmSync(next, { force: true });
  symlinkSync(join("versions", id), next);
  renameSync(next, join(dir, "active"));
}

function symlinks(root: string, prefix = ""): string[] {
  const found: string[] = [];
  for (const name of readdirSync(join(root, prefix))) {
    const relative = join(prefix, name);
    if (relative === "node_modules") continue;
    const stat = lstatSync(join(root, relative));
    if (stat.isSymbolicLink()) found.push(relative);
    else if (stat.isDirectory()) found.push(...symlinks(root, relative));
  }
  return found;
}

function save(dir: string, record: JsonObject): void {
  const updates = join(dir, "updates");
  mkdirSync(updates, { recursive: true });
  writeFileSync(
    join(updates, `${record.id}.json`),
    `${JSON.stringify(record, null, 2)}\n`,
  );
}
