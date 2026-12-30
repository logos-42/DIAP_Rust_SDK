#!/usr/bin/env python3
"""Long-lived DIAP bridge daemon.

Owns exactly one iroh node for a DIAP identity. CLI and MCP adapters connect to
this process through a local Unix socket instead of each starting their own
node with the same Ed25519 identity.
"""
from __future__ import annotations

import asyncio
import fcntl
import json
import os
import sys
from pathlib import Path

from diap_service import DiapService, bridge_socket_path


async def main() -> int:
    path = bridge_socket_path()
    Path(path).parent.mkdir(parents=True, exist_ok=True)
    # Only one bridge daemon per DIAP_HOME: a second one would start a second iroh node
    # with the same identity and steal the socket.
    lock_path = f"{path}.lock"
    lock_file = open(lock_path, "w")
    try:
        fcntl.flock(lock_file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print(f"diap bridge already running (lock {lock_path})", file=sys.stderr, flush=True)
        return 1
    lock_file.write(str(os.getpid()))
    lock_file.flush()
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    except OSError:
        pass
    service = DiapService()
    stop = asyncio.Event()

    async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            line = await asyncio.wait_for(reader.readline(), timeout=30)
            request = json.loads(line.decode("utf-8"))
            cmd = request.get("cmd")
            if cmd == "status":
                result = await service.status()
            elif cmd == "address":
                await service.start()
                result = {"node_id": service.node_id(), "did": service.did(), "peer_addr": service.address()}
            elif cmd == "peers":
                result = {"peers": list(service.config.peers)}
            elif cmd == "send":
                result = await service.send(
                    str(request.get("to", "")),
                    str(request.get("text", "")),
                    chat_id=request.get("chat_id"),
                    thread_id=request.get("thread_id"),
                    reply_to=request.get("reply_to"),
                )
            elif cmd == "receive":
                result = {"messages": await service.receive(timeout=float(request.get("timeout", 5)))}
            elif cmd == "stop":
                result = {"stopping": True}
                stop.set()
            else:
                raise ValueError(f"unknown bridge command: {cmd}")
            response = {"ok": True, "result": result}
        except Exception as exc:  # noqa: BLE001
            response = {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
        try:
            writer.write((json.dumps(response, ensure_ascii=False) + "\n").encode("utf-8"))
            await writer.drain()
        except Exception:
            pass
        try:
            writer.close()
            await writer.wait_closed()
        except Exception:
            pass

    await service.start()
    server = await asyncio.start_unix_server(handle, path=path)
    try:
        os.chmod(path, 0o600)
    except OSError:
        pass
    print(f"diap bridge listening on {path} node_id={service.node_id()}", flush=True)
    try:
        await stop.wait()
    finally:
        server.close()
        await server.wait_closed()
        await service.stop()
        try:
            os.unlink(path)
        except OSError:
            pass
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(asyncio.run(main()))
    except KeyboardInterrupt:
        raise SystemExit(0)
