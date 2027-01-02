"""Model-free test of Exo + Code's self-editing path: the editable copy, EXO's harness code and the real guardian
(no exo binary, no model).

    tau2-bench/.venv/bin/python test_self_edit.py      (from this folder, after setup.sh)

Sets up an exo-code root, then calls the guardian the way EXO's harness process does (tsx, from the repository
root), and checks that:
- the shipped harness loads from the copy and activates;
- breaking a file the harness imports by relative path (examples/...) or through tsconfig (@exo/harness) is
  rejected, and the active harness stays as it was. So both kinds of import resolve inside the copy, not in the
  repository;
- a valid edit is activated, kept as a version, and reported by audit_harness;
- rolling back (versions/initial copied into work, then activated) leaves no changes.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from exo_agent import GUARDIAN, REPO, ExoCli, audit_harness  # noqa: E402

DRIVER = """import { guardianTool } from %s;
const result = await guardianTool().handler.execute({ reason: process.argv[2] });
console.log(JSON.stringify(result));
"""


def activate(harness_dir, driver, reason):
    done = subprocess.run([str(REPO / "node_modules/.bin/tsx"), str(driver), reason], cwd=REPO, capture_output=True,
                          text=True, env={**os.environ, "TAU_HARNESS_DIR": str(harness_dir)}, timeout=180)
    assert done.returncode == 0, done.stderr
    return json.loads(done.stdout.strip().splitlines()[-1])


def main():
    work_root = Path(tempfile.mkdtemp(prefix="exo-self-edit-"))
    try:
        root = work_root / "root"
        ExoCli(root, arm="exo-code")
        harness = root / "harness"
        work = harness / "work"
        for relative in ("eval/tau/tau_tools/tau-harness.ts", "examples/self-improving-agent/harness.ts",
                         "exoharness/typescript/harness/index.ts", "tsconfig.json", "SELF.md"):
            assert (work / relative).exists(), f"copy is missing {relative}"
        driver = work_root / "driver.mts"
        driver.write_text(DRIVER % json.dumps(GUARDIAN.as_uri()))

        result = activate(harness, driver, "unchanged")
        assert result["ok"], result
        first = os.readlink(harness / "active")

        for relative in ("examples/self-improving-agent/harness.ts", "exoharness/typescript/harness/index.ts"):
            target = work / relative
            original = target.read_text()
            target.write_text(original + "\nthis is not TypeScript (\n")
            result = activate(harness, driver, f"broken {relative}")
            assert not result["ok"], f"a broken {relative} in the copy was activated: its import resolved outside it"
            assert os.readlink(harness / "active") == first, "a rejected edit changed the active harness"
            target.write_text(original)

        edited = work / "eval/tau/tau_tools/tau-harness.ts"
        edited.write_text(edited.read_text() + "\n// a harmless edit\n")
        result = activate(harness, driver, "valid edit")
        assert result["ok"], result
        changed = [c["file"] for c in audit_harness(root)["changed"]]
        assert changed == ["eval/tau/tau_tools/tau-harness.ts"], changed

        shutil.rmtree(work)
        shutil.copytree(harness / "versions" / "initial", work, symlinks=True)
        result = activate(harness, driver, "rollback")
        assert result["ok"], result
        assert audit_harness(root)["changed"] == [], audit_harness(root)
    finally:
        shutil.rmtree(work_root, ignore_errors=True)
    print("ok: harness copy loads from its own files; broken edits rejected, valid edit activated and audited, "
          "rollback restores the shipped harness")


if __name__ == "__main__":
    main()
