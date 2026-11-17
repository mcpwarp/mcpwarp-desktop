"""Python mcp 2.x Client (default mode="auto") against a URL. usage: py-client.py URL [mode]"""
import asyncio
import json
import sys
import time

from mcp.client.client import Client

t0 = time.monotonic()


def log(**o):
    print(json.dumps({"t": int((time.monotonic() - t0) * 1000), **o}, default=str), flush=True)


async def main():
    url = sys.argv[1]
    mode = sys.argv[2] if len(sys.argv) > 2 else "auto"
    progress = []

    async def on_progress(p, total, message):
        progress.append(p)
        log(kind="progress", p=p, total=total)

    try:
        async with Client(url, mode=mode) as c:
            log(kind="connected")
            tools = await c.list_tools()
            log(kind="tools", names=[t.name for t in tools.tools])
            r = await c.call_tool("progress", {"steps": 3}, progress_callback=on_progress)
            log(kind="call", text=r.content[0].text if r.content else None, progressCount=len(progress))
    except Exception as e:
        log(kind="error", name=type(e).__name__, message=str(e)[:600])
        sys.exit(1)


asyncio.run(asyncio.wait_for(main(), 60))
