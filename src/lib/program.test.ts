import { beforeEach, describe, expect, it, vi } from "vitest";
import { api, type ProgramCheck } from "./api";
import { commandParts, envMap, programFill, readSetup } from "./command";
import { HOLD_MS, ProgramFlow } from "./program.svelte";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const checked: ProgramCheck = { program: "/opt/s", args: [], cwd: null, kind: "path" };

describe("adding a program", () => {
  const check = vi.spyOn(api, "programCheck");
  const add = vi.spyOn(api, "serverAdd");

  beforeEach(() => {
    vi.useFakeTimers();
    check.mockReset().mockResolvedValue(checked);
    add.mockReset().mockResolvedValue(undefined);
  });

  /** What the form sends for a pasted setup. */
  function form() {
    const r = readSetup('"roblox": {"command": "/opt/a b/s", "args": ["-v"], "env": {"TOKEN": "t"}}');
    const f = programFill("servers" in r ? r.servers[0] : expect.fail());
    if ("error" in f) expect.fail(f.error);
    return { type: "stdio" as const, ...commandParts(f.command, f.argsText), env: envMap(f.rows) };
  }

  /** On the confirmation, read to the end, past the first moment. */
  async function confirming() {
    const flow = new ProgramFlow();
    await flow.review("roblox", form());
    flow.seen = true;
    vi.advanceTimersByTime(HOLD_MS);
    return flow;
  }

  it("adds what was confirmed", async () => {
    const flow = await confirming();
    expect(check).toHaveBeenCalledWith("/opt/a b/s", ["-v"], "");
    expect(flow.check).toEqual(checked);
    expect(add).not.toHaveBeenCalled();
    expect(await flow.add()).toBe(true);
    expect(add).toHaveBeenCalledExactlyOnceWith("roblox", {
      type: "stdio",
      command: "/opt/a b/s",
      args: ["-v"],
      env: { TOKEN: "t" },
    });
  });

  it("ignores the second click of a double click", async () => {
    const flow = new ProgramFlow();
    const first = flow.review("roblox", form());
    void flow.review("other", form());
    await first;
    flow.seen = true;
    expect(await flow.add()).toBe(false);
    vi.advanceTimersByTime(HOLD_MS - 1);
    expect(await flow.add()).toBe(false);
    expect(add).not.toHaveBeenCalled();
    expect(check).toHaveBeenCalledOnce();
    vi.advanceTimersByTime(1);
    expect(flow.canAdd).toBe(true);
  });

  it("waits until everything was shown", async () => {
    const flow = await confirming();
    flow.seen = false;
    expect(await flow.add()).toBe(false);
    expect(add).not.toHaveBeenCalled();
  });

  it("goes back, and asks again from the start", async () => {
    const flow = await confirming();
    flow.back();
    expect(flow.check).toBeNull();
    expect(await flow.add()).toBe(false);
    // A double click on Back: the buttons of the form wait too.
    expect(flow.held).toBe(true);
    vi.advanceTimersByTime(HOLD_MS);
    await flow.review("renamed", form());
    expect(flow.canAdd).toBe(false);
    flow.seen = true;
    vi.advanceTimersByTime(HOLD_MS);
    expect(await flow.add()).toBe(true);
    expect(add).toHaveBeenCalledExactlyOnceWith("renamed", expect.anything());
  });

  it("shows the form with the error when adding or checking fails", async () => {
    const flow = await confirming();
    add.mockRejectedValueOnce("The keychain said no.");
    expect(await flow.add()).toBe(false);
    expect([flow.check, flow.error, flow.busy]).toEqual([null, "The keychain said no.", false]);

    vi.advanceTimersByTime(HOLD_MS);
    check.mockRejectedValueOnce("Couldn't find it.");
    await flow.review("roblox", form());
    expect([flow.check, flow.error, flow.busy]).toEqual([null, "Couldn't find it.", false]);
  });
});
