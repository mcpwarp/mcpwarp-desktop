"""stdio server on Python mcp 1.x (FastMCP) or 2.x (MCPServer), whichever is installed."""
import asyncio
import importlib.metadata
import sys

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


print(f"e2e-py-v{major} ready", file=sys.stderr, flush=True)
mcp.run("stdio")
