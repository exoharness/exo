"""Model-free test of bedrock_shim.py with the client EXO actually uses: the Anthropic JS SDK from EXO's own
node_modules, pointed at the shim, once with messages.create and once with messages.stream (as EXO's turn loop
does). A fake Bedrock client stands in for boto3 and records what the shim sends.

    tau2-bench/.venv/bin/python test_bedrock_shim.py      (from this folder, after setup.sh)

Checks: the body Bedrock receives is the SDK's request without `model`/`stream`, with `anthropic_version` and cache
points on the last tool, the system prompt and the latest message; the model name maps to its Bedrock
id; the SDK gets back a normal message and a streamed tool call (the streamed events are re-sent as server-sent
events the SDK can assemble). Cache-point edge cases: tool results, thinking blocks (never marked), a request that
already has cache points, and caching turned off.
"""
import io
import json
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from bedrock_shim import BEDROCK_VERSION, BedrockShim, bedrock_body  # noqa: E402

USAGE = {"input_tokens": 12, "output_tokens": 5}
MESSAGE = {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
           "content": [{"type": "text", "text": "Hello from Bedrock"}], "stop_reason": "end_turn",
           "stop_sequence": None, "usage": USAGE}
STREAM = [
    {"type": "message_start", "message": {**MESSAGE, "content": [], "stop_reason": None}},
    {"type": "content_block_start", "index": 0,
     "content_block": {"type": "tool_use", "id": "toolu_1", "name": "get_current_time", "input": {}}},
    {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"tz\": "}},
    {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "\"UTC\"}"}},
    {"type": "content_block_stop", "index": 0},
    {"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": None}, "usage": {"output_tokens": 9}},
    {"type": "message_stop", "amazon-bedrock-invocationMetrics": {"inputTokenCount": 12}},
]


class FakeBedrock:
    def __init__(self):
        self.requests = []

    def invoke_model(self, modelId, body):
        self.requests.append((modelId, json.loads(body)))
        return {"body": io.BytesIO(json.dumps(MESSAGE).encode())}

    def invoke_model_with_response_stream(self, modelId, body):
        self.requests.append((modelId, json.loads(body)))
        return {"body": [{"chunk": {"bytes": json.dumps(e).encode()}} for e in STREAM]}


CLIENT = r"""
const Anthropic = require("@anthropic-ai/sdk").default;
const client = new Anthropic({ apiKey: "local-bedrock-shim", authToken: null, baseURL: process.argv[1] });
const tools = [{ name: "get_current_time", description: "time", input_schema: { type: "object", properties: { tz: { type: ["string", "null"] } }, required: ["tz"], additionalProperties: false } }];
const body = { model: "claude-haiku-5-5", max_tokens: 16384, system: "You are a bank agent.", messages: [{ role: "user", content: "hi" }], tools };
(async () => {
  const created = await client.messages.create(body);
  const streamed = await client.messages.stream(body).finalMessage();
  console.log(JSON.stringify({ created, streamed }));
})().catch((e) => { console.error(e); process.exit(1); });
"""


def main():
    fake = FakeBedrock()
    shim = BedrockShim(port=0, client=fake)
    try:
        out = subprocess.run(["node", "-e", CLIENT, shim.url], cwd=HERE.parents[1], capture_output=True,
                             text=True, timeout=60)
        assert out.returncode == 0, out.stderr
        result = json.loads(out.stdout)
    finally:
        shim.close()

    assert result["created"]["content"] == [{"type": "text", "text": "Hello from Bedrock"}], result["created"]
    streamed = result["streamed"]
    assert streamed["stop_reason"] == "tool_use", streamed
    assert streamed["content"][0]["type"] == "tool_use" and streamed["content"][0]["input"] == {"tz": "UTC"}, streamed
    assert streamed["usage"]["output_tokens"] == 9, streamed["usage"]

    assert len(fake.requests) == 2, fake.requests
    point = {"type": "ephemeral"}
    for model_id, body in fake.requests:
        assert model_id == "us.anthropic.claude-haiku-5-5", model_id
        assert body["anthropic_version"] == BEDROCK_VERSION and "model" not in body and "stream" not in body, body
        assert body["max_tokens"] == 16384, body
        # cache points: last tool, end of system prompt, latest message
        assert body["tools"][-1]["name"] == "get_current_time" and body["tools"][-1]["cache_control"] == point
        assert body["system"] == [{"type": "text", "text": "You are a bank agent.", "cache_control": point}], body
        assert body["messages"][-1]["content"] == [{"type": "text", "text": "hi", "cache_control": point}], body
    check_cache_points()
    print("ok: Anthropic SDK -> shim -> Bedrock body with cache points; message and streamed tool call come back intact")


def check_cache_points():
    point = {"type": "ephemeral"}
    turn = [{"role": "user", "content": "hi"},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "t", "signature": "s"},
                                              {"type": "tool_use", "id": "t1", "name": "x", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "r"}]}]
    body = bedrock_body({"model": "m", "system": "s", "messages": turn, "tools": [{"name": "a"}, {"name": "b"}]})
    assert "cache_control" not in body["tools"][0] and body["tools"][1]["cache_control"] == point
    assert body["messages"][-1]["content"][0]["cache_control"] == point  # the tool result
    assert "cache_control" not in json.dumps(body["messages"][:-1])        # earlier messages untouched
    assert turn[2]["content"][0] == {"type": "tool_result", "tool_use_id": "t1", "content": "r"}  # input not mutated
    thinking_last = [{"role": "assistant", "content": [{"type": "text", "text": "a"},
                                                       {"type": "thinking", "thinking": "t", "signature": "s"}]}]
    body = bedrock_body({"model": "m", "messages": thinking_last})
    assert body["messages"][0]["content"][0]["cache_control"] == point and "cache_control" not in body["messages"][0]["content"][1]
    already = {"model": "m", "system": [{"type": "text", "text": "s", "cache_control": point}], "messages": turn[:1]}
    assert bedrock_body(already)["messages"] == turn[:1]  # a request with its own cache points is left alone
    off = bedrock_body({"model": "m", "system": "s", "messages": turn, "tools": [{"name": "a"}]}, cache=False)
    assert "cache_control" not in json.dumps(off) and off["system"] == "s"


if __name__ == "__main__":
    main()
