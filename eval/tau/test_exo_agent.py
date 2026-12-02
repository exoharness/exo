"""Model-free test of ExoTauAgent in the real τ-Banking environment.

    tau2-bench/.venv/bin/python test_exo_agent.py      (from this folder, after setup.sh)

A fake `exo` program (written below, pointed to by $EXO_BIN) plays EXO: on `thread send` it reads the tool list
and policy from the bridge, calls τ's KB `shell` through the bridge, and replies with what it saw. τ's real
banking environment answers the tool call, as the orchestrator would. The test checks that:
- the agent spec carries EXO's harness module and, as its instructions, the system prompt τ gives every agent;
- the bridge serves τ's own tool schemas;
- an EXO tool call reaches τ as an assistant tool call, and τ's result reaches EXO's handler;
- the end of an EXO turn reaches τ as a plain message to the customer, with no tool calls;
- a turn without tool calls works, and every reply names its EXO conversation.
"""
import json
import os
import stat
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent

FAKE_EXO = r'''#!{python}
import json, os, sys, urllib.request
from pathlib import Path

args = sys.argv[1:]
root = Path(args[args.index("--root") + 1])
command = args[:args.index("--root")]
log = root / "fake-exo.json"
state = json.loads(log.read_text()) if log.exists() else {{"agent": False, "threads": {{}}}}

def save():
    log.write_text(json.dumps(state))

def bridge(path, body=None):
    url = os.environ["TAU_BRIDGE_URL"] + path
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, data=data, headers={{"content-type": "application/json"}})
    return json.loads(urllib.request.urlopen(request).read())

if command[:3] == ["vault", "secret", "create"]:
    state["secret"] = {{"value": os.environ[command[command.index("--token-env") + 1]],
                       "origin": command[command.index("--allow-origin") + 1]}}
elif command[:2] == ["agent", "get"]:
    if not state["agent"]:
        sys.exit("agent not found")
elif command[:2] == ["agent", "create"]:
    state["agent"] = True
    state["create"] = command
elif command[:2] == ["thread", "create"]:
    state["threads"][command[3]] = []
elif command[:2] == ["thread", "send"]:
    thread, text = command[3], command[4]
    state.setdefault("arms_seen", []).append(os.environ.get("TAU_EXO_ARM"))
    names = [tool["name"] for tool in bridge("/tools")["tools"]]
    assert "shell" in names and "unlock_discoverable_agent_tool" in names, names
    events = state["threads"][thread]  # oldest first, in EXO's event format
    turn_id = f"turn-{{sum(e['data']['type'] == 'turn_ended' for e in events) + 1}}"
    def event(data):
        events.append({{"turn_id": turn_id, "data": data}})
    event({{"type": "messages", "messages": [{{"role": "user", "content": text}}]}})
    if turn_id == "turn-1":
        result = bridge("/call", {{"name": "shell", "arguments": {{"command": "grep -ril 'cash back' . | head -3"}}}})["result"]
        event({{"type": "messages", "messages": [{{"role": "assistant", "content": [{{"type": "output_text", "text": "saw: " + result.strip().splitlines()[0]}}]}}]}})
    else:
        event({{"type": "messages", "messages": [{{"role": "assistant", "content": "Is there anything else I can help with?"}}]}})
    event({{"type": "turn_ended"}})
elif command[:1] == ["run"]:  # saving the thread's sandbox environment (no model turn)
    state.setdefault("environments", []).append(json.loads(Path(command[command.index("--environment-file") + 1]).read_text()))
elif command[:2] == ["thread", "events"]:
    print(json.dumps({{"events": list(reversed(state["threads"][command[3]]))}}))
else:
    sys.exit(f"unexpected command {{command}}")
save()
'''


def main():
    work = Path(tempfile.mkdtemp(prefix="exo-test-"))
    fake = work / "exo"
    fake.write_text(FAKE_EXO.format(python=sys.executable))
    fake.chmod(fake.stat().st_mode | stat.S_IEXEC)
    os.environ["EXO_BIN"] = str(fake)
    os.environ["EXO_SHIM_PORT"] = "0"  # any free port; the shim makes no Bedrock call in this test
    os.environ["PATH"] = f"{HERE / 'node_modules' / '.bin'}{os.pathsep}{os.environ['PATH']}"  # srt for τ's KB shell
    sys.path.insert(0, str(HERE))

    import exo_agent
    from tau2.data_model.message import UserMessage
    from tau2.runner import build_environment, get_tasks
    from tau2.runner.build import _derive_read_log_allowlist

    task = get_tasks("banking_knowledge", task_ids=["task_018"])[0]
    env = build_environment("banking_knowledge", env_kwargs={
        "retrieval_variant": "terminal_use", "task": task, "read_log_allowlist": _derive_read_log_allowlist(task)})
    os.environ["FAKE_MODEL_KEY"] = "fake-key"
    a = exo_agent.ExoTauAgent(tools=env.get_tools(), domain_policy=env.get_policy(), llm="fake-model",
                              exo_root=work / "root", arm="exo", route="anthropic", key_env="FAKE_MODEL_KEY")
    saved = json.loads((work / "root" / "fake-exo.json").read_text())
    assert saved["secret"] == {"value": "fake-key", "origin": "https://api.anthropic.com"}, saved["secret"]
    spec = Path(saved["create"][2]).read_text()
    assert "base_url" not in spec and "max_output_tokens: 16384" in spec and "tool_creation: true" in spec, spec
    assert f"harness: {exo_agent.HARNESS}" in spec and "name: fake-model" in spec, spec
    assert spec.split("---\n", 2)[2].strip() == a.system_prompt.strip()  # τ's instructions + policy, verbatim
    assert "rho-bank" in spec.lower()
    state = a.get_init_state()
    try:
        out, state = a.generate_next_message(UserMessage(role="user", content="My cash back looks wrong."), state)
        assert [c.name for c in out.tool_calls] == ["shell"] and not out.content, out
        assert out.tool_calls[0].arguments == {"command": "grep -ril 'cash back' . | head -3"}
        assert out.raw_data["exo_thread"] == a.thread
        result = env.get_response(out.tool_calls[0])
        assert not result.error and result.content.strip(), result

        out, state = a.generate_next_message(result, state)
        assert not out.tool_calls, out
        assert out.content == "saw: " + result.content.strip().splitlines()[0], out.content

        out, state = a.generate_next_message(UserMessage(role="user", content="No, that's all."), state)
        assert out.content == "Is there anything else I can help with?" and not out.tool_calls, out
        assert json.loads((work / "root" / "fake-exo.json").read_text())["arms_seen"] == ["exo", "exo"]
        roles = [m.role for m in state.messages]
        assert roles == ["user", "assistant", "tool", "assistant", "user", "assistant"], roles
    finally:
        a.stop()

    # Bedrock route with fresh roots (the E0 control): one template, a separate copy per trial.
    trials = []
    for _ in range(2):
        b = exo_agent.ExoTauAgent(tools=env.get_tools(), domain_policy=env.get_policy(), llm="claude-haiku-5-5",
                                  exo_root=work / "e0", arm="control", fresh=True)
        if not trials:  # while one trial is open, a second is refused (τ must run with --max-concurrency 1)
            try:
                exo_agent.ExoTauAgent(tools=env.get_tools(), domain_policy=env.get_policy(), llm="claude-haiku-5-5",
                                      exo_root=work / "e0", fresh=True)
                raise AssertionError("a concurrent trial must be refused")
            except RuntimeError as e:
                assert "--max-concurrency 1" in str(e)
        trials.append(b)
        b.stop()
        (work / "e0" / "template" / "model-usage.jsonl").write_text('{"label": "training"}\n')  # a frozen root's log
    template = json.loads((work / "e0" / "template" / "fake-exo.json").read_text())
    shim_url = exo_agent.bedrock_shim().url
    assert template["secret"] == {"value": exo_agent.SHIM_TOKEN, "origin": shim_url}, template["secret"]
    spec = (work / "e0" / "template" / "tau.md").read_text()
    assert f"base_url: {shim_url}" in spec and "name: claude-haiku-5-5" in spec, spec
    assert "tool_creation: false" in spec, spec  # Control: no tool creation
    assert all((b.exo.root / "arm").read_text() == "control" and b.exo.env["TAU_EXO_ARM"] == "control" for b in trials)
    try:
        exo_agent.ExoCli(work / "e0" / "template", "exo")
        raise AssertionError("a root set up as control must refuse arm exo")
    except SystemExit:
        pass
    assert not template["threads"], "the template root must never hold a trial"
    roots = [b.exo.root for b in trials]
    assert roots[0] != roots[1] and all(r.parent == (work / "e0" / "trials").resolve() for r in roots), roots
    assert not (trials[1].exo.root / "model-usage.jsonl").exists()  # a trial copy starts with no usage of its own
    for b in trials:
        threads = json.loads((b.exo.root / "fake-exo.json").read_text())["threads"]
        assert list(threads) == [b.thread], threads  # each copy holds only its own trial
    check_training_helpers()
    print("ok: tool call bridged to τ and back; turn ends become customer messages; "
          "Bedrock route and fresh per-trial roots set up correctly")


def exo_agent_briefs():
    import exo_agent
    return exo_agent.TASK_BRIEF


def check_training_helpers():
    import train_exo
    tasks = [f"task_{i:03d}" for i in range(10)]
    assert train_exo.order(tasks, 300, 1) == train_exo.order(list(reversed(tasks)), 300, 1)  # fixed by seed and pass
    assert train_exo.order(tasks, 300, 1) != train_exo.order(tasks, 300, 2)
    sim = {"reward_info": {"reward": 0.0, "db_check": {"db_match": False},
                           "action_checks": [{"action": {"name": "log_verification", "arguments": {"user_id": "u1"},
                                                         "requestor": "assistant"}, "action_match": True},
                                             {"action": {"name": "apply_for_credit_card", "arguments": {},
                                                         "requestor": "user"}, "action_match": False},
                                             {"action": {"name": "call_discoverable_agent_tool",
                                                         "arguments": {"agent_tool_name": "x_1"}},
                                              "action_match": False}]},
           "messages": [{"raw_data": None}, {"raw_data": {"exo_thread": "trial-abc"}}]}
    text = train_exo.reflection_text(sim, "exo-code")
    assert text.startswith("This conversation has been graded") and "rebuild_and_restart_exo" in text, text
    assert "If nothing is worth keeping, say so and stop." in text and "cost_usd" in text, text
    shown = json.loads(text.split("Grader feedback:\n", 1)[1])
    assert shown["reward"] == 0.0 and shown["database_matches"] is False, shown
    assert shown["expected_actions"][0] == {"by": "agent", "action": "log_verification",
                                            "arguments": {"user_id": "u1"}, "made": True}, shown
    assert shown["expected_actions"][1]["by"] == "customer" and not shown["expected_actions"][1]["made"], shown
    control = train_exo.reflection_text(sim, "control")
    assert "remember it now" in control and "skill" not in control.split("Grader feedback")[0], control
    assert "rebuild_and_restart_exo" not in train_exo.reflection_text(sim, "exo")
    assert "/workspace/exo" in exo_agent_briefs()["exo-code"] and "/workspace/exo" not in exo_agent_briefs()["exo"]
    assert "install_skill" not in exo_agent_briefs()["control"] and "cost_usd" in exo_agent_briefs()["control"]
    assert train_exo.thread_of(sim) == "trial-abc"


if __name__ == "__main__":
    main()
