"""stdio server on Python mcp 1.x (FastMCP) or 2.x (MCPServer), whichever is installed.

usage: py-server.py [serve|reject]; reject (2.x only): 2026 only.
"""
import asyncio
import importlib.metadata
import sys

import anyio
from mcp.server.stdio import stdio_server
from mcp.shared.message import SessionMessage
from mcp.types import ErrorData, JSONRPCError, SamplingMessage, TextContent

major = int(importlib.metadata.version("mcp").split(".")[0])
if major >= 2:
    from mcp.server.mcpserver import Context, MCPServer as Server
else:
    from mcp.server.fastmcp import Context, FastMCP as Server

mcp = Server(f"e2e-py-v{major}")


@mcp.tool()
def echo(text: str) -> str:
    return text


@mcp.tool()
async def progress(steps: int, ctx: Context) -> str:
    for i in range(1, steps + 1):
        await asyncio.sleep(0.1)
        await ctx.report_progress(i, steps)
    return f"done {steps}"


@mcp.tool()
async def poke(ctx: Context) -> str:
    if major >= 2:
        await ctx.notify_tools_changed()
    else:
        await ctx.session.send_tool_list_changed()
    return "poked"


@mcp.tool()
async def ask(ctx: Context) -> str:
    question = SamplingMessage(role="user", content=TextContent(type="text", text="who?"))
    answer = await ctx.session.create_message([question], max_tokens=10)
    return answer.content.text


async def run_2026_only():
    """The SDK has no such mode and serves 2025 for good after a first
    `initialize`, so every `initialize` is turned down in front of it."""
    async with stdio_server() as (read, write), anyio.create_task_group() as tg:
        passed, rest = anyio.create_memory_object_stream(0)

        async def turn_down_initialize():
            async with passed:
                async for item in read:
                    message = getattr(item, "message", None)
                    if getattr(message, "method", None) != "initialize":
                        await passed.send(item)
                        continue
                    requested = message.params["protocolVersion"]
                    error = ErrorData(
                        code=-32022,
                        message=f"Unsupported protocol version: {requested}",
                        data={"supported": ["2026-07-28"], "requested": requested},
                    )
                    await write.send(SessionMessage(JSONRPCError(jsonrpc="2.0", id=message.id, error=error)))

        tg.start_soon(turn_down_initialize)
        server = mcp._lowlevel_server
        await server.run(rest, write, server.create_initialization_options())


print(f"e2e-py-v{major} ready", file=sys.stderr, flush=True)
if sys.argv[1:] == ["reject"]:
    anyio.run(run_2026_only)
else:
    mcp.run("stdio")
