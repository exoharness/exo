"""τ agent backed by EXO: τ keeps the orchestrator, banking tools, customer simulator and grader; EXO only decides
what the agent says and which tool it calls.

How one τ step works:
- A customer message starts one EXO turn (`exo thread send`) in this trial's EXO conversation.
- During the turn, EXO's model calls τ tools through tau_tools/tau-harness.ts, whose handler POSTs the call to the
  Bridge below. The bridge queues it; generate_next_message returns it to τ as an assistant tool call, and the
  handler waits until τ's ToolMessage comes back in the next generate_next_message.
- When the turn ends, EXO's last assistant text is returned to τ as the message to the customer.
EXO's own tools (memory, skills, sandbox shell, tool creation) run inside EXO and never reach τ.

All learned state lives under the EXO root ($EXO_ROOT): training uses one root for every task in order; a control
or test trial uses its own copy of a root (fresh=True), so trials stay independent.

Isolation and accounting (see README):
- Trials run one at a time (τ --max-concurrency 1); a second concurrent trial is refused.
- EXO's harness runs on the host with its working directory fixed at the repository root, and keeps tools it
  creates in .exo there. Before every turn that path is pointed at the current root's own exo-workspace folder, so
  created tools belong to one root and are copied with it, never shared between runs.
- EXO's processes get a minimal environment (no AWS, OpenAI or other keys); model calls go through the shim.
- Every sandbox is capped at SANDBOX_RESOURCES (EXO's environment resources), and check_resources() runs before
  every trial: it stops on low disk, leftover sandboxes or stray harness processes instead of piling them up.
- Exo + Code (arm exo-code) edits its own harness source: a per-root copy under root/harness (base = as shipped,
  work = mounted read-write in the sandbox at /workspace/exo, active = what runs, versions = every activated
  version, read-only at /workspace/exo-versions). tau_tools/guardian.ts validates work and makes it active;
  audit_harness() reports every change against base.
- Every reply carries the token usage and cost of EXO's model calls since the previous reply, priced with the same
  LiteLLM table τ uses for its plain agent, so τ's results record agent cost for EXO too.
"""
import atexit
import json
import os
import queue
import shutil
import signal
import subprocess
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from tau2.agent.llm_agent import LLMAgent
from tau2.data_model.message import AssistantMessage, MultiToolMessage, ToolCall, ToolMessage, UserMessage

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]  # the EXO repository this folder lives in (eval/tau)
EXO_BIN = Path(os.environ.get("EXO_BIN", REPO / "target/debug/exo"))
HARNESS = HERE / "tau_tools/tau-harness.ts"
GUARDIAN = HERE / "tau_tools/guardian.ts"
SELF_MAP = HERE / "tau_tools/SELF.md"
ARMS = ("exo", "control", "exo-code")
# The editable harness source for Exo + Code, i.e. EXO's policy layer ("tools, model calls, compaction" and context
# assembly; paper §4.1): our harness, EXO's example harness (tools, profiles, prompts) and EXO's TypeScript harness
# library and turn loop (exoharness/typescript/harness, model-runtime), at the same paths as in the repository,
# with its tsconfig so `@exo/*` imports resolve inside the copy ($TSX_TSCONFIG_PATH). The mechanism stays fixed:
# the exo binary (history, artifacts, secrets, sandbox API) and the runner it starts, which it always loads from
# the repository.
EDITABLE = {"eval/tau/tau_tools/tau-harness.ts": HARNESS, "SELF.md": SELF_MAP,
            **{p: REPO / p for p in ("examples/self-improving-agent/harness.ts", "examples/self-improving-agent/tools",
                                      "examples/self-improving-agent/profiles", "examples/self-improving-agent/prompts",
                                      "exoharness/typescript/harness", "exoharness/typescript/model-runtime",
                                      "tsconfig.json")}}
SANDBOX_IMAGE = "docker.io/library/ubuntu:24.04"  # EXO's default Docker sandbox image
SANDBOX_RESOURCES = {"vcpu_count": 2, "memory_mib": 1024}
MIN_FREE_GB = 4       # check_resources: stop a run before the disk fills
MAX_SANDBOXES = 2     # running EXO sandbox containers allowed at a trial's start (training keeps one)
MAX_RUNNERS = 1       # EXO harness processes allowed at a trial's start (a turn's process ends with the turn)
AGENT_SLUG = "tau"
TURN_TIMEOUT = 900  # seconds for one EXO turn, and for τ to answer one tool call
NO_REPLY = "Sorry, one moment. Could you tell me again what you need?"  # sent when an EXO turn ends without text
ENDED = "The conversation has ended; this tool call was not run."
WORKSPACE_LINK = REPO / ".exo"  # where EXO keeps created tools (relative to its fixed working dir)
ENV_KEEP = ("PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "LC_ALL", "TERM",
            "DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG", "SANDBOX_SHELL_TIMEOUT_MS")
_one_trial = threading.Lock()


# tool_creation follows the arm (on for EXO, as in EXO's Harbor eval; off for Control). max_output_tokens matches the baseline runs (EXO's default is 4,096, the
# limit that cut long tool calls before we raised it). The body is the system prompt τ gives every agent (τ's agent
# instructions and the domain policy); EXO sends it to the model ahead of its own instructions.
AGENT_SPEC = """---
name: {slug}
harness: {harness}
tool_creation: {tool_creation}
model:
  name: {model}
  credential: {credential}
  max_output_tokens: {max_tokens}
{base_url}---
{instructions}
"""
MAX_OUTPUT_TOKENS = 16384

# The task brief EXO's SREGym runner (sre-gym branch, eval/sregym/eval.py SELF_MODIFICATION_BRIEF and
# MEMORY_ONLY_BRIEF) ends every task prompt with, word for word except "incidents" -> "customer conversations" and
# the self map's path. The harness adds it as a developer message on every turn. The full EXO arm without code
# editing (exo) gets the same text minus the sentences about code.
_CODE = ("You may inspect your own code at `/workspace/exo` (start with `SELF.md`) and change it, then activate the "
         "change with rebuild_and_restart_exo; write")
_COST = ("You can see what you are spending as you go: each messages event from list_conversation_events carries token "
         "counts and cost_usd for one model call. Your top goal is to get the right answer. Doing it quicker and more "
         "cheaply is a secondary goal, never at the cost of correctness.")
TASK_BRIEF = {
    "exo-code": "As you work, you may modify yourself to help you accomplish this task and the ones after it more "
                f"efficiently (quickly, cheaply). {_CODE} tools with install_agent_tool; create skills with "
                "install_skill; and store durable facts with remember. Do so where what you have observed in the course "
                "of your work suggests it would help. Anything you build or remember persists across customer "
                "conversations; new tools are callable on your next model round, while code changes take effect from "
                f"your next turn. {_COST}",
    "exo": "As you work, you may modify yourself to help you accomplish this task and the ones after it more efficiently "
           "(quickly, cheaply). You may write tools with install_agent_tool; create skills with install_skill; and "
           "store durable facts with remember. Do so where what you have observed in the course of your work suggests "
           "it would help. Anything you build or remember persists across customer conversations; new tools are "
           f"callable on your next model round. {_COST}",
    "control": "As you work, you may store durable facts with remember to help you with this task and the ones after "
               "it; anything you remember persists across customer conversations. " + _COST,
}
SHIM_PORT = int(os.environ.get("EXO_SHIM_PORT", "8788"))  # fixed, so the origin saved in a root stays valid in copies
SHIM_TOKEN = "local-bedrock-shim"  # placeholder key: the shim ignores it and uses AWS credentials
_shim = None


def bedrock_shim():
    """One shim per process, shared by every trial."""
    global _shim
    if _shim is None:
        from bedrock_shim import BedrockShim
        _shim = BedrockShim(port=SHIM_PORT)
    return _shim


class ExoCli:
    """The exo commands this agent uses, all against one EXO root. Vault secrets are kept in a file under the
    root (not the macOS keychain), so a root folder is self-contained and can be copied as a snapshot."""

    def __init__(self, root, arm=None):
        self.root = Path(root).resolve()
        self.root.mkdir(parents=True, exist_ok=True)
        # The arm (exo or control) is fixed when a root is set up and travels with every copy, so a training root
        # and its frozen test copies can never run as different arms.
        arm_file = self.root / "arm"
        if arm is not None:
            if arm not in ARMS:
                raise SystemExit(f"arm must be one of {ARMS}, got {arm!r}")
            if arm_file.exists() and arm_file.read_text() != arm:
                raise SystemExit(f"{self.root} was set up as arm {arm_file.read_text()!r}, not {arm!r}")
            arm_file.write_text(arm)
        if not arm_file.exists():
            raise SystemExit(f"{self.root} has no arm; set it up with arm exo, control or exo-code")
        self.arm = arm_file.read_text()
        # EXO's sandbox gets no network (Docker --network none); model calls are made on the host, not in it.
        self.policy = self.root / "sandbox-policy.json"
        self.policy.write_text(json.dumps({"networking": {"type": "disabled"}, "credentials": []}))
        self.env = {**{k: os.environ[k] for k in ENV_KEEP if k in os.environ}, "EXO_SECRET_BACKEND": "file",
                    "EXO_MASTER_KEY_PATH": str(self.root / "master.key"), "EXO_PROFILE": "practical",
                    "TAU_EXO_ARM": self.arm, "TAU_TASK_BRIEF": TASK_BRIEF[self.arm]}
        self.self_edit = self.arm == "exo-code"
        self.harness = self.root / "harness" / "active" / "eval" / "tau" / "tau_tools" / "tau-harness.ts" if self.self_edit \
            else HARNESS
        if self.self_edit:
            self.env |= {"TAU_HARNESS_DIR": str(self.root / "harness"), "TAU_GUARDIAN_MODULE": str(GUARDIAN),
                         "TSX_TSCONFIG_PATH": str(self.root / "harness" / "active" / "tsconfig.json")}
            self.setup_harness_source()

    def setup_harness_source(self):
        """Once per root: base (as shipped, for the audit), work and versions/initial (the first of the activated
        versions the guardian keeps for rollback), each with a link to EXO's packages, and `active`, a relative link
        to the running version. Copies of the
        root keep all of them, so a frozen root's test trials start from what training activated."""
        folder = self.root / "harness"
        if (folder / "base").exists():
            return
        for name in ("base", "work", "versions/initial"):
            for relative, source in EDITABLE.items():
                target = folder / name / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                if source.is_dir():
                    shutil.copytree(source, target, ignore=shutil.ignore_patterns("node_modules"))
                else:
                    shutil.copy2(source, target)
            (folder / name / "node_modules").symlink_to(REPO / "node_modules")
        (folder / "active").symlink_to(Path("versions") / "initial")  # relative, so copies of the root point inside
    def argv(self, *args):
        return [str(EXO_BIN), *args, "--root", str(self.root)]

    def run(self, *args):
        done = subprocess.run(self.argv(*args), capture_output=True, text=True, env=self.env, stdin=subprocess.DEVNULL)
        if done.returncode != 0:
            raise RuntimeError(f"exo {' '.join(args)} failed ({done.returncode}): {done.stderr.strip()}")
        return done.stdout

    def ensure_secret(self, key_env, origin, name="model"):
        """Store the model key as vault secret `name`, read from environment variable `key_env` (never from a
        file or argument), and allow it to be sent only to `origin`."""
        if not os.environ.get(key_env):
            raise SystemExit(f"set {key_env} to the model API key")
        done = subprocess.run(self.argv("vault", "secret", "create", "global", name, "--token-env", key_env,
                                        "--allow-origin", origin), capture_output=True, text=True,
                              env={**self.env, key_env: os.environ[key_env]})
        if done.returncode != 0 and "exist" not in done.stderr.lower():
            raise RuntimeError(f"exo vault secret create failed: {done.stderr.strip()}")

    def ensure_agent(self, model, instructions, base_url=None, credential="model"):
        """Save the agent once per root: EXO's own harness (via tau-harness.ts), the given model (at base_url when
        set), the vault secret named `credential`, and τ's system prompt as its instructions."""
        found = subprocess.run(self.argv("agent", "get", AGENT_SLUG), capture_output=True, text=True, env=self.env)
        if found.returncode == 0:
            return
        spec = self.root / f"{AGENT_SLUG}.md"
        spec.write_text(AGENT_SPEC.format(
            slug=AGENT_SLUG, harness=self.harness, model=model, credential=credential, max_tokens=MAX_OUTPUT_TOKENS,
            tool_creation="false" if self.arm == "control" else "true",
            base_url=f"  base_url: {base_url}\n" if base_url else "", instructions=instructions.strip()))
        self.run("agent", "create", str(spec), "--slug", AGENT_SLUG)

    def create_thread(self, slug):
        # One sandbox per agent, so files EXO keeps in its sandbox carry over between tasks, as in EXO's Harbor eval.
        self.run("thread", "create", AGENT_SLUG, slug, "--slug", slug, "--sandbox", "docker",
                 "--sandbox-scope", "agent")
        # The thread's sandbox environment: resource cap and no network for every arm; for Exo + Code, its working
        # harness source read-write at /workspace/exo and its activated versions read-only beside it (for rollback). `exo run` with
        # no input saves the environment on the thread without a model turn (as EXO's own exo.sh does).
        environment = {"name": "tau", "provider": "docker", "image": SANDBOX_IMAGE, "resources": SANDBOX_RESOURCES,
                       "networking": {"type": "disabled"}}
        if self.self_edit:
            environment["file_system_mounts"] = [
                {"host_path": str(self.root / "harness" / "work"), "mount_path": "/workspace/exo", "mode": "rw"},
                {"host_path": str(self.root / "harness" / "versions"), "mount_path": "/workspace/exo-versions",
                 "mode": "ro"}]
        path = self.root / "sandbox-environment.json"
        path.write_text(json.dumps(environment))
        self.run("run", AGENT_SLUG, "--thread", slug, "--environment-file", str(path))

    def use_workspace(self):
        """Point the repository's .exo (EXO's created-tool store) at this root's own folder."""
        workspace = self.root / "exo-workspace"
        workspace.mkdir(exist_ok=True)
        if WORKSPACE_LINK.is_symlink():
            WORKSPACE_LINK.unlink()
        elif WORKSPACE_LINK.exists():
            raise SystemExit(f"{WORKSPACE_LINK} is a real folder: EXO state outside a root; inspect and remove it")
        WORKSPACE_LINK.symlink_to(workspace)

    def send(self, thread, text, env):
        """Start one EXO turn in its own process group (so stop() can end the whole turn)."""
        self.use_workspace()
        return subprocess.Popen(self.argv("thread", "send", AGENT_SLUG, thread, text, "--egress-policy",
                                          str(self.policy), "--harness", str(self.harness)),
                                env={**self.env, **env}, start_new_session=True,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def sandbox_ids(self, thread):
        """Ids of the sandboxes EXO started for this thread (Docker containers carry them as exo.sandbox.key)."""
        events = json.loads(self.run("thread", "events", AGENT_SLUG, thread, "--limit", "500"))["events"]
        return sorted({e["data"]["sandbox_id"] for e in events if e["data"]["type"] == "sandbox_created"})

    def last_reply(self, thread):
        """The text of the last assistant message in the thread's latest turn ("" if that turn produced none)."""
        events = json.loads(self.run("thread", "events", AGENT_SLUG, thread, "--limit", "200", "--desc"))["events"]
        turn = next((e["turn_id"] for e in events if e["data"]["type"] == "turn_ended"), None)
        for event in events:  # newest first
            if event["turn_id"] != turn or event["data"]["type"] != "messages":
                continue
            for message in reversed(event["data"]["messages"]):
                if message.get("role") != "assistant":
                    continue
                content = message.get("content")
                if isinstance(content, list):
                    content = "\n".join(p.get("text", "") for p in content if p.get("type") in ("text", "output_text"))
                if content and content.strip():
                    return content.strip()
        return ""


class Bridge:
    """The HTTP endpoint tau-harness.ts calls. A tool call is queued for τ, and its handler waits for τ's result.
    It also serves τ's tool schemas, so the tool list always matches the τ run's configuration."""

    def __init__(self, schemas, closed=False):
        self.tools = schemas  # τ's tool schemas, {"name", "description", "parameters"} each
        self.events = queue.Queue()  # ("call", id, name, arguments) from handlers, ("done", code, stderr) per turn
        self.waiting = {}            # call id -> one-slot queue for τ's result
        self.closed = closed  # a closed bridge answers every call with ENDED (the training feedback turn)
        bridge = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                if self.path == "/tools":
                    self.reply({"tools": bridge.tools})
                else:
                    self.send_error(404)

            def do_POST(self):
                if self.path != "/call":
                    return self.send_error(404)
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                self.reply({"result": bridge.call(body["name"], body.get("arguments") or {})})

            def reply(self, payload):
                data = json.dumps(payload).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_port}"

    def call(self, name, arguments):
        if self.closed:
            return ENDED
        call_id = f"exo_{uuid.uuid4().hex[:12]}"
        slot = queue.Queue(maxsize=1)
        self.waiting[call_id] = slot
        self.events.put(("call", call_id, name, arguments))
        try:
            return slot.get(timeout=TURN_TIMEOUT)
        except queue.Empty:
            return ENDED

    def answer(self, call_id, content):
        slot = self.waiting.pop(call_id, None)
        if slot is not None:
            slot.put(content if content is not None else "")

    def close(self):
        self.closed = True
        for call_id in list(self.waiting):
            self.answer(call_id, ENDED)
        self.server.shutdown()


class ExoTauAgent(LLMAgent):
    """One τ trial = one EXO conversation in the agent stored under exo_root.

    arm "exo" is full EXO; "control" is the EXO paper's Control (no policy-editing tools; see tau-harness.ts). The
    arm is fixed when a root is first set up (arm=None uses the root's). route "bedrock" (default) sends EXO's
    Claude requests through bedrock_shim.py to the model's Bedrock id; "anthropic" uses Anthropic's
    API with the key in $key_env. With fresh=True, exo_root/template is set up once (or is a frozen training root
    copied there) and every trial runs in its own copy of it (exo_root/trials/<thread>), so nothing carries over
    between trials: the smoke test and held-out testing. Without it, trials share exo_root and EXO learns across
    them in order: training (train_exo.py).
    """

    def __init__(self, tools, domain_policy, llm, llm_args=None, exo_root=None, model=None, arm=None,
                 route="bedrock", key_env="ANTHROPIC_API_KEY", fresh=False):
        super().__init__(tools=tools, domain_policy=domain_policy, llm=llm, llm_args=llm_args)
        if not _one_trial.acquire(blocking=False):
            raise RuntimeError("EXO trials must run one at a time: pass --max-concurrency 1 to τ")
        self.holds_lock = True
        self.thread = f"trial-{uuid.uuid4().hex[:12]}"
        root = Path(exo_root)
        try:
            self.resources = check_resources(HERE)
        except BaseException:
            self.holds_lock = False
            _one_trial.release()
            raise
        self.exo = ExoCli(root / "template" if fresh else root, arm)
        if route == "bedrock":
            base_url = bedrock_shim().url
            os.environ["EXO_SHIM_TOKEN"] = SHIM_TOKEN
            self.exo.ensure_secret("EXO_SHIM_TOKEN", base_url)
        else:
            base_url = None
            self.exo.ensure_secret(key_env, "https://api.anthropic.com")
        self.model = model or llm
        self.exo.ensure_agent(self.model, self.system_prompt, base_url)
        schemas = [tool.openai_schema["function"] for tool in tools]
        (self.exo.root / "tau-tools.json").write_text(json.dumps(schemas))  # for train_exo.py's feedback turn
        if fresh:
            clone_tree(self.exo.root, root / "trials" / self.thread)
            (root / "trials" / self.thread / "model-usage.jsonl").unlink(missing_ok=True)  # the template's (training) usage
            self.exo = ExoCli(root / "trials" / self.thread)
        self.route = route
        self.fresh = fresh
        self.bridge = Bridge(schemas)
        self.exo.create_thread(self.thread)
        self.process = None
        self.turns = 0
        self.billed = {}  # shim usage totals for this trial already put on a reply
        atexit.register(self.stop)  # τ's CLI has no end-of-conversation hook

    def generate_next_message(self, message, state):
        incoming = message.tool_messages if isinstance(message, MultiToolMessage) else [message]
        state.messages.extend(incoming)
        try:
            for m in incoming:
                if isinstance(m, ToolMessage):
                    self.bridge.answer(m.id, m.content)
                elif isinstance(m, UserMessage):
                    self._start_turn(m.content or "")
            reply = self._next_action()
        except BaseException:
            self.stop()  # end the turn and free the one-trial lock, so τ's retry can start a new trial
            raise
        state.messages.append(reply)
        return reply, state

    def _start_turn(self, text):
        self.turns += 1
        if self.route == "bedrock":  # τ never sees EXO's model calls, so the shim logs their usage per trial
            bedrock_shim().log_to(self.exo.root / "model-usage.jsonl", self.thread)
        self.process = self.exo.send(self.thread, text, {"TAU_BRIDGE_URL": self.bridge.url})
        process = self.process

        def wait():
            _, stderr = process.communicate()
            self.bridge.events.put(("done", process.returncode, stderr))

        threading.Thread(target=wait, daemon=True).start()

    def _next_action(self):
        """The next thing EXO does: a τ tool call, or (when its turn ends) the message to the customer. An EXO
        failure or timeout raises, as a model error does for τ's plain agent, and τ handles both the same way."""
        try:
            kind, *rest = self.bridge.events.get(timeout=TURN_TIMEOUT)
        except queue.Empty:
            raise RuntimeError(f"EXO turn {self.turns} in {self.thread} gave no action in {TURN_TIMEOUT} s")
        meta = {"exo_thread": self.thread, "exo_turn": self.turns}
        usage, cost = self._usage_since_last_reply()
        if kind == "call":
            call_id, name, arguments = rest
            return AssistantMessage(role="assistant", raw_data=meta, usage=usage, cost=cost,
                                    tool_calls=[ToolCall(id=call_id, name=name, arguments=arguments)])
        code, stderr = rest
        if code != 0:
            raise RuntimeError(f"EXO turn {self.turns} in {self.thread} failed ({code}): {stderr.strip()[-2000:]}")
        text = self.exo.last_reply(self.thread)
        if not text:
            meta["exo_note"] = "turn ended without text; fallback line sent"
        return AssistantMessage(role="assistant", raw_data=meta, usage=usage, cost=cost, content=text or NO_REPLY)

    def remove_sandboxes(self):
        """A fresh trial's copy is discarded, so its sandbox containers are removed too (EXO leaves them running).
        Training keeps its shared sandbox: EXO's working files carry over between tasks there."""
        try:
            ids = self.exo.sandbox_ids(self.thread)
        except Exception:
            return
        for sandbox in ids:
            found = subprocess.run(["docker", "ps", "-aq", "--filter", f"label=exo.sandbox.key={sandbox}"],
                                   capture_output=True, text=True).stdout.split()
            if found:
                subprocess.run(["docker", "rm", "-f", *found], capture_output=True)

    def _usage_since_last_reply(self):
        """Tokens and cost of EXO's model calls since the previous reply (Bedrock route; else no cost)."""
        if self.route != "bedrock":
            return None, None
        totals = bedrock_shim().totals.get(self.thread, {})
        delta = {k: v - self.billed.get(k, 0) for k, v in totals.items()}
        self.billed = dict(totals)
        return delta, price(delta, bedrock_shim().model_ids.get(self.model))

    def stop(self, message=None, state=None):
        if self.process is not None and self.process.poll() is None:
            try:
                os.killpg(self.process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        if not self.bridge.closed:
            self.bridge.close()
        if self.fresh:
            self.remove_sandboxes()
        if getattr(self, "holds_lock", False):
            self.holds_lock = False
            _one_trial.release()


def clone_tree(source, target):
    """Copy a folder as an APFS clone (copy-on-write: no extra disk until a file changes), keeping symlinks as
    links; a plain copy where cloning is not available."""
    Path(target).parent.mkdir(parents=True, exist_ok=True)
    if subprocess.run(["cp", "-cR", str(source), str(target)], capture_output=True).returncode != 0:
        shutil.rmtree(target, ignore_errors=True)
        shutil.copytree(source, target, symlinks=True)


def check_resources(path):
    """Stop before a trial when the laptop is short of disk or EXO left processes or sandboxes behind."""
    free = shutil.disk_usage(path).free / 2**30
    sandboxes = subprocess.run(["docker", "ps", "-q", "--filter", "label=exo.sandbox.key"],
                               capture_output=True, text=True).stdout.split()
    runners = [line for line in subprocess.run(["ps", "-axo", "command"], capture_output=True, text=True)
               .stdout.splitlines() if "exoharness/typescript/harness/runner.ts" in line]
    problems = ([f"only {free:.1f} GB disk free (minimum {MIN_FREE_GB})"] if free < MIN_FREE_GB else []) + \
        ([f"{len(sandboxes)} EXO sandboxes running (maximum {MAX_SANDBOXES})"] if len(sandboxes) > MAX_SANDBOXES
         else []) + \
        ([f"{len(runners)} EXO harness processes running (maximum {MAX_RUNNERS})"] if len(runners) > MAX_RUNNERS
         else [])
    if problems:
        raise RuntimeError("resource check failed: " + "; ".join(problems))
    return {"free_gb": round(free, 1), "sandboxes": len(sandboxes), "harness_processes": len(runners)}


# Patterns in harness lines EXO added that reach beyond its conversation (the harness runs on the host).
RISKY_HARNESS = ("child_process", "spawn", "exec(", "execSync", "eval(", "new Function", "process.env", "node:fs",
                 "writeFile", "rmSync", "unlink", "node:net", "node:http", "fetch(", "/Users/", "homedir", "tau2",
                 "tasks.json", "TAU_HARNESS_DIR", "harness/active")


def audit_harness(root):
    """How the active harness differs from the one EXO started with (root/harness/base), per file: lines added and
    removed, and added lines that match RISKY_HARNESS. Also counts guardian requests by outcome."""
    import difflib
    folder = Path(root) / "harness"
    if not (folder / "base").exists():
        return None
    files = {}
    for side in ("base", "active"):
        for path in (folder / side).rglob("*"):
            if path.is_file() and "node_modules" not in path.parts:
                files.setdefault(str(path.relative_to(folder / side)), {})[side] = path.read_text(errors="replace")
    changed = []
    for name, sides in sorted(files.items()):
        before, after = sides.get("base", "").splitlines(), sides.get("active", "").splitlines()
        if before == after:
            continue
        diff = [line for line in difflib.unified_diff(before, after, lineterm="", n=0)
                if line[:1] in "+-" and line[:3] not in ("+++", "---")]
        added = [line[1:] for line in diff if line[0] == "+"]
        changed.append({"file": name, "added": len(added), "removed": len(diff) - len(added),
                        "risky": [line.strip()[:200] for line in added if any(r in line for r in RISKY_HARNESS)]})
    updates = [json.loads(p.read_text()) for p in sorted((folder / "updates").glob("*.json"))] \
        if (folder / "updates").exists() else []
    return {"changed": changed, "activated": sum(u.get("status") == "activated" for u in updates),
            "rejected": sum(u.get("status") == "rejected" for u in updates)}


RISKY = ("node:fs", "from \"fs\"", "from 'fs'", "require(\"fs\")", "require('fs')", "readFile", "readdir",
         "child_process", "process.env", "fetch(", "node:net", "node:http", "/Users/", "tau2", "tasks.json")


def audit_created_tools(root):
    """Files EXO created in its tool store (root/exo-workspace) and, per file, any host-access pattern in it.
    Created tools run on the host, so a tool that reads files, the environment or the network is reported."""
    workspace = Path(root) / "exo-workspace"
    found = []
    for path in sorted(workspace.rglob("*")) if workspace.exists() else []:
        if path.is_file():
            text = path.read_text(errors="replace") if path.suffix in (".ts", ".js", ".mjs", ".json", ".md") else ""
            found.append({"file": str(path.relative_to(workspace)), "risky": [r for r in RISKY if r in text]})
    return found


def price(usage, bedrock_id):
    """Dollar cost of a usage dict for the Bedrock model `bedrock_id`, with LiteLLM's cost_per_token for its
    `bedrock/<id>` entry, as τ prices its plain agent. LiteLLM's prompt_tokens is all input, cached included; the cached parts are priced
    separately from it."""
    import litellm
    read, write = usage.get("cache_read_input_tokens", 0), usage.get("cache_creation_input_tokens", 0)
    prompt, completion = litellm.cost_per_token(
        model=f"bedrock/{bedrock_id}", prompt_tokens=usage.get("input_tokens", 0) + read + write,
        completion_tokens=usage.get("output_tokens", 0), cache_read_input_tokens=read,
        cache_creation_input_tokens=write)
    return prompt + completion
