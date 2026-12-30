#!/usr/bin/python3
"""Fails unless the state disk accepts a write and the bridge answers a request."""

import json
import os
import socket

LOCAL_CID = 1
BRIDGE_PORT = 3

if not os.path.ismount("/var/lib/exo"):
    raise SystemExit("the state disk is not mounted")
with open("/var/lib/exo/.health", "w") as file:
    os.fsync(file.fileno())

with socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM) as connection:
    connection.settimeout(5)
    connection.connect((LOCAL_CID, BRIDGE_PORT))
    request = json.dumps({"frame": "request", "id": 1, "request": {"operation": "ping"}}).encode()
    connection.sendall(len(request).to_bytes(8, "big") + request)
    with connection.makefile("rb") as replies:
        reply = json.loads(replies.read(int.from_bytes(replies.read(8), "big")))
if "Ok" not in reply["result"]:
    raise SystemExit(f"the bridge rejected a ping: {reply}")
