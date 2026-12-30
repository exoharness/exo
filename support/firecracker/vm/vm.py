#!/usr/bin/env python3
"""Runs Exo's Firecracker backend on macOS, in a small Linux VM."""

from __future__ import annotations

import argparse
import base64
import fcntl
import hashlib
import json
import os
import shlex
import shutil
import socket
import subprocess
import sys
import threading
from pathlib import Path

SOURCE = Path(__file__).resolve().parent
REPOSITORY = SOURCE.parents[2]
EXEC_PORT = 2
BRIDGE_PORT = 3
STATE_BYTES = 256 << 30


def port_pair(value: str) -> tuple[int, int]:
    mac, _, guest = value.partition(":")
    pair = int(mac), int(guest or mac)
    if not all(1024 <= port <= 65535 for port in pair):
        raise ValueError("ports must be between 1024 and 65535")
    return pair


def tcp_forwards(pairs: list[tuple[int, int]]) -> list[dict]:
    return [{"host": {"tcp": {"port": mac}}, "vsockPort": guest} for mac, guest in pairs]


def port_list(pairs: list[tuple[int, int]]) -> str:
    return ",".join(str(guest) for _, guest in pairs)


def build(directory: Path, base_image: str | None) -> Path:
    command = ["docker", "build", "--platform", "linux/arm64", "--file", SOURCE / "Dockerfile"]
    if base_image:
        command += ["--build-arg", f"BASE_IMAGE={base_image}"]
    subprocess.run([*command, "--output", directory / "image", REPOSITORY], check=True)
    launcher = directory / "launcher"
    sources = [SOURCE / "main.swift", SOURCE / "entitlements.plist"]
    if not launcher.exists() or launcher.stat().st_mtime < max(path.stat().st_mtime for path in sources):
        staged = directory / "launcher.new"
        subprocess.run(["swiftc", "-O", "-o", staged, sources[0]], check=True)
        subprocess.run(["codesign", "--force", "--sign", "-", "--entitlements", sources[1], staged], check=True)
        staged.rename(launcher)
    return launcher


def run(options: argparse.Namespace) -> None:
    directory = options.directory
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    directory.chmod(0o700)
    lock = os.open(directory / "lock", os.O_CREAT | os.O_RDWR, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(f"a Firecracker VM is already running from {directory}")
    # The launcher replaces this process and holds the lock until it exits.
    os.set_inheritable(lock, True)
    launcher = build(directory, options.base_image)
    state = directory / "state.img"
    if not state.exists():
        with state.open("wb") as file:
            file.truncate(STATE_BYTES)
    image = directory / "image"
    mac = bytes([0x02, *hashlib.sha256(str(directory).encode()).digest()[:5]])
    sockets = {"exec.sock": EXEC_PORT}
    if not options.base_image:
        sockets["bridge.sock"] = BRIDGE_PORT
    configuration = {
        "kernel": str(image / "kernel"),
        "initrd": str(image / "initrd"),
        "disks": [
            {"path": str(image / "root.squashfs"), "readOnly": True},
            {"path": str(state), "readOnly": False},
        ],
        "mac": mac.hex(":"),
        "cpus": options.cpus,
        "memoryMib": options.memory_gib * 1024,
        "hostToGuest": [
            {"host": {"unix": {"path": str(directory / name)}}, "vsockPort": port}
            for name, port in sockets.items()
        ]
        + tcp_forwards(options.publish),
        "guestToHost": tcp_forwards(options.host_port),
        "arguments": f"firecracker_vm.publish={port_list(options.publish)} "
        f"firecracker_vm.host={port_list(options.host_port)}",
    }
    os.execv(launcher, [str(launcher), json.dumps(configuration)])


def execute(options: argparse.Namespace) -> None:
    connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        connection.connect(str(options.directory / "exec.sock"))
    except OSError as error:
        sys.exit(f"no Firecracker VM is running from {options.directory}: {error}")
    connection.sendall(base64.b64encode(shlex.join(options.command).encode()) + b"\n")

    def send_input() -> None:
        with connection.makefile("wb") as output:
            shutil.copyfileobj(sys.stdin.buffer, output)
        connection.shutdown(socket.SHUT_WR)

    if sys.stdin.isatty():
        connection.shutdown(socket.SHUT_WR)
    else:
        threading.Thread(target=send_input, daemon=True).start()
    pending = b""
    while data := connection.recv(1 << 16):
        pending += data
        sys.stdout.buffer.write(pending[:-3])
        sys.stdout.buffer.flush()
        pending = pending[-3:]
    if len(pending) != 3 or not pending.isdigit():
        sys.exit("the Firecracker VM closed the connection before the command finished")
    sys.stdout.buffer.flush()
    os._exit(int(pending))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=Path.home() / ".exo/firecracker-vm")
    commands = parser.add_subparsers(required=True)
    start = commands.add_parser("run", help="build and run the VM in the foreground")
    start.add_argument("--base-image", help="run this image's firecracker-vm-service instead of Exo's")
    start.add_argument(
        "--publish",
        type=port_pair,
        action="append",
        default=[],
        metavar="MAC[:VM]",
        help="serve a TCP port of the VM's localhost on the Mac's localhost",
    )
    start.add_argument(
        "--host-port",
        type=port_pair,
        action="append",
        default=[],
        metavar="MAC[:VM]",
        help="serve a TCP port of the Mac's localhost on the VM's localhost",
    )
    start.add_argument("--cpus", type=int, default=min(os.cpu_count() or 1, 8))
    start.add_argument("--memory-gib", type=int, default=8)
    start.set_defaults(action=run)
    command = commands.add_parser("exec", help="run a command as root in the running VM")
    command.add_argument("command", nargs=argparse.REMAINDER)
    command.set_defaults(action=execute)
    options = parser.parse_args()
    options.directory = options.directory.expanduser().absolute()
    options.action(options)


if __name__ == "__main__":
    main()
