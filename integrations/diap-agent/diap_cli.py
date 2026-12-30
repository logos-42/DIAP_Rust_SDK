#!/usr/bin/env python3
"""DIAP command line client for any agent that can run a terminal command."""
from __future__ import annotations

import argparse
import asyncio
import json
import sys

from diap_service import DiapService


async def run(args: argparse.Namespace) -> int:
    service = DiapService()
    try:
        if args.command == "address":
            await service.start()
            print(json.dumps({"node_id": service.node_id(), "did": service.did(), "peer_addr": service.address()}, ensure_ascii=False, indent=2))
            return 0
        if args.command == "status":
            print(json.dumps(await service.status(), ensure_ascii=False, indent=2))
            return 0
        if args.command == "peers":
            print(json.dumps({"peers": list(service.config.peers)}, ensure_ascii=False, indent=2))
            return 0
        if args.command == "send":
            result = await service.send(args.to, args.text)
            print(json.dumps(result, ensure_ascii=False, indent=2))
            return 0 if result.get("sent") else 1
        if args.command == "receive":
            messages = await service.receive(timeout=args.timeout)
            print(json.dumps({"messages": messages}, ensure_ascii=False, indent=2))
            return 0
        return 2
    finally:
        await service.stop()


def main() -> int:
    parser = argparse.ArgumentParser(prog="diap", description="DIAP peer-to-peer agent client")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("address")
    sub.add_parser("status")
    sub.add_parser("peers")
    p_send = sub.add_parser("send")
    p_send.add_argument("to")
    p_send.add_argument("text")
    p_recv = sub.add_parser("receive")
    p_recv.add_argument("--timeout", type=float, default=5.0)
    args = parser.parse_args()
    try:
        return asyncio.run(run(args))
    except KeyboardInterrupt:
        return 130
    except Exception as exc:
        print(f"{type(exc).__name__}: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
