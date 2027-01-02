"""Anthropic's Messages API on localhost, answered by Amazon Bedrock, so EXO can run the same Bedrock Claude model
as the baseline runs without changing EXO.

EXO calls Claude through the official Anthropic SDK with a configurable base URL. Bedrock's Claude API takes the
same request body (without `model` and `stream`, plus `anthropic_version`) and streams the same events, so each
request is passed through as is:
- POST /v1/messages        -> bedrock-runtime InvokeModel
- POST /v1/messages, stream -> InvokeModelWithResponseStream, re-sent as server-sent events
The `model` name picks the Bedrock model id (MODEL_IDS, or $EXO_BEDROCK_MODEL). AWS credentials and region come
from the usual AWS chain ($AWS_REGION_NAME, default us-east-1, as in run_experiment.py). The shim listens on
127.0.0.1 only and ignores the API key header.

Prompt caching: EXO sets no cache points, and neither Anthropic nor Bedrock caches without them. With cache=True
(the default; $EXO_CACHE=0 turns it off) the shim marks three, in the order the prompt is cached: the last tool, the
end of the system prompt, and the latest message. The baseline runs cache the same way. Caching changes cost and speed,
not the model's output. A request that already carries cache_control is left as it is.

Effort: EXO sets no effort. With $EXO_EFFORT (low/medium/high/...) the shim adds output_config.effort, exactly what
τ's plain agent sends to Bedrock for the same setting (LiteLLM passes `output_config` through unchanged), so both
arms of a comparison think at the same depth.

One tool call per response: EXO stores each tool call of a response as its own assistant message, and its history
rebuild (crates/executor/src/message_history.rs) marks every call followed by another assistant message as "tool
execution did not complete before the previous turn ended". So when the model makes parallel calls, all but the
last reach it as failures although they ran (18-24% of EXO's tool calls in the first Haiku runs). The shim sets
tool_choice.disable_parallel_tool_use, so each response makes at most one call and every result reaches the model
as it was. $EXO_PARALLEL_TOOLS=1 turns this off.
"""
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import boto3
from botocore.exceptions import BotoCoreError, ClientError

BEDROCK_VERSION = "bedrock-2023-05-31"
MODEL_IDS = {"claude-haiku-5-5": "us.anthropic.claude-haiku-5-5",  # the id the Haiku baseline runs used
             "claude-sonnet-5-5": "us.anthropic.claude-sonnet-5-5",
             "claude-opus-5-5": "us.anthropic.claude-opus-5-5"}


CACHE_POINT = {"type": "ephemeral"}
UNCACHEABLE = ("thinking", "redacted_thinking")  # blocks that cannot carry cache_control


def bedrock_body(request, beta_header=None, cache=True, effort=None, serial_tools=True):
    """The Anthropic request as Bedrock's InvokeModel body, with cache points added when cache is True and
    output_config.effort when effort is set (and the request has no output_config of its own)."""
    body = {key: value for key, value in request.items() if key not in ("model", "stream")}
    if effort and "output_config" not in body:
        body["output_config"] = {"effort": effort}
    if serial_tools and body.get("tools"):
        body["tool_choice"] = {"type": "auto", **(body.get("tool_choice") or {}), "disable_parallel_tool_use": True}
    body["anthropic_version"] = BEDROCK_VERSION
    if beta_header:
        body["anthropic_beta"] = [b.strip() for b in beta_header.split(",") if b.strip()]
    if cache and "cache_control" not in json.dumps(body):
        add_cache_points(body)
    return body


def add_cache_points(body):
    """Mark the last tool, the end of the system prompt and the latest message as cache points (3 of the 4 allowed)."""
    if body.get("tools"):
        body["tools"] = [*body["tools"][:-1], {**body["tools"][-1], "cache_control": CACHE_POINT}]
    if isinstance(body.get("system"), str) and body["system"]:
        body["system"] = [{"type": "text", "text": body["system"], "cache_control": CACHE_POINT}]
    elif isinstance(body.get("system"), list) and body["system"]:
        body["system"] = [*body["system"][:-1], {**body["system"][-1], "cache_control": CACHE_POINT}]
    if body.get("messages"):
        last = body["messages"][-1]
        blocks = last["content"]
        if isinstance(blocks, str):
            blocks = [{"type": "text", "text": blocks}]
        marked = max((i for i, b in enumerate(blocks) if b.get("type") not in UNCACHEABLE), default=None)
        if marked is not None:
            blocks = [{**b, "cache_control": CACHE_POINT} if i == marked else b for i, b in enumerate(blocks)]
            body["messages"] = [*body["messages"][:-1], {**last, "content": blocks}]


class BedrockShim:
    def __init__(self, port=0, model_ids=None, client=None, cache=None):
        self.cache = os.environ.get("EXO_CACHE", "1") != "0" if cache is None else cache
        self.effort = os.environ.get("EXO_EFFORT") or None
        self.serial_tools = os.environ.get("EXO_PARALLEL_TOOLS") != "1"
        self.model_ids = dict(model_ids or MODEL_IDS)
        if os.environ.get("EXO_BEDROCK_MODEL"):
            self.model_ids = {name: os.environ["EXO_BEDROCK_MODEL"] for name in self.model_ids}
        self.client = client or boto3.client(
            "bedrock-runtime", region_name=os.environ.get("AWS_REGION_NAME") or "us-east-1")
        self.calls = 0
        self.usage_log = None  # JSONL path: one line per Bedrock response with its token usage
        self.label = None      # what the current requests belong to (a trial's thread)
        self.totals = {}       # label -> summed usage, read by exo_agent.py to put cost on τ messages
        self.checked = set()   # labels whose first request's prompt check is logged
        shim = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                if self.path.split("?")[0] != "/v1/messages":
                    return self.error(404, "not_found_error", f"unknown path {self.path}")
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                model_id = shim.model_ids.get(request.get("model"))
                if model_id is None:
                    return self.error(400, "invalid_request_error", f"no Bedrock model for {request.get('model')!r}")
                body = json.dumps(bedrock_body(request, self.headers.get("anthropic-beta"), shim.cache, shim.effort,
                                               shim.serial_tools))
                shim.calls += 1
                self.streaming = False
                try:
                    if request.get("stream"):
                        usage = self.stream(shim.client.invoke_model_with_response_stream(modelId=model_id, body=body))
                    else:
                        response = shim.client.invoke_model(modelId=model_id, body=body)
                        payload = json.loads(response["body"].read())
                        usage = payload.get("usage") or {}
                        self.send_json(200, payload)
                    shim.record(model_id, usage, request)
                except (ClientError, BotoCoreError) as e:
                    if self.streaming:  # headers already sent: end the stream with an error event
                        data = {"type": "error", "error": {"type": "api_error", "message": str(e)}}
                        self.wfile.write(f"event: error\ndata: {json.dumps(data)}\n\n".encode())
                    else:
                        status = (getattr(e, "response", None) or {}).get("ResponseMetadata", {}).get(
                            "HTTPStatusCode", 500)
                        self.error(status, "api_error", str(e))

            def stream(self, response):
                """Re-send Bedrock's events as server-sent events; returns the response's token usage."""
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.end_headers()  # HTTP/1.0: the stream ends when the connection closes
                self.streaming = True
                usage = {}
                for event in response["body"]:
                    if "chunk" in event:
                        data = json.loads(event["chunk"]["bytes"])
                        data.pop("amazon-bedrock-invocationMetrics", None)
                        if data["type"] == "message_start":
                            usage.update(data["message"].get("usage") or {})
                        elif data["type"] == "message_delta":
                            usage.update(data.get("usage") or {})
                    else:  # a Bedrock exception event inside the stream
                        name, detail = next(iter(event.items()))
                        data = {"type": "error", "error": {"type": "api_error", "message": f"{name}: {detail}"}}
                    self.wfile.write(f"event: {data['type']}\ndata: {json.dumps(data)}\n\n".encode())
                    self.wfile.flush()
                return usage

            def error(self, status, kind, message):
                self.send_json(status, {"type": "error", "error": {"type": kind, "message": message}})

            def send_json(self, status, payload):
                data = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_port}"

    def log_to(self, path, label):
        """Send the usage of the following requests to `path` (JSONL), tagged with `label`."""
        self.usage_log, self.label = path, label

    def record(self, model_id, usage, request=None):
        counts = {"input_tokens": usage.get("input_tokens") or 0, "output_tokens": usage.get("output_tokens") or 0,
                  "cache_read_input_tokens": usage.get("cache_read_input_tokens") or 0,
                  "cache_creation_input_tokens": usage.get("cache_creation_input_tokens") or 0,
                  # part of output_tokens (already priced there); logged to see the effort setting at work
                  "thinking_tokens": (usage.get("output_tokens_details") or {}).get("thinking_tokens") or 0,
                  "model_calls": 1}
        total = self.totals.setdefault(self.label, {})
        for key, value in counts.items():
            total[key] = total.get(key, 0) + value
        row = {"time": time.time(), "label": self.label, "model": model_id, **counts}
        if request is not None and self.label not in self.checked:
            # Once per label (a trial, or its feedback turn): what the model was offered, to show each arm's prompt.
            self.checked.add(self.label)
            prompt = json.dumps(request.get("system", "")) + json.dumps(request.get("messages", [])[:2])
            row["prompt_check"] = {"tools": sorted(t.get("name", "") for t in request.get("tools") or []),
                                   "self_edit_prompt": "/workspace/exo/SELF.md" in prompt,
                                   "skills_prompt": "install_skill" in prompt,
                                   "task_brief": "list_conversation_events carries token counts" in prompt,
                                   "effort": self.effort, "one_tool_call_per_response": self.serial_tools}
        if self.usage_log is not None:
            with open(self.usage_log, "a") as f:
                f.write(json.dumps(row) + "\n")

    def close(self):
        self.server.shutdown()
        self.server.server_close()  # release the port for the next process
