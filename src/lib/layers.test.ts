import { describe, expect, it } from "vitest";
import { LayerStack } from "./layers";

describe("LayerStack", () => {
  it("closes only the top layer", () => {
    const stack = new LayerStack();
    const closed: string[] = [];
    const popSheet = stack.push(() => closed.push("sheet"));
    const popMenu = stack.push(() => {
      closed.push("menu");
      popMenu();
    });
    expect(stack.closeTop()).toBe(true);
    expect(closed).toEqual(["menu"]);
    expect(stack.size).toBe(1);
    popSheet();
    popSheet();
    expect(stack.size).toBe(0);
    expect(stack.closeTop()).toBe(false);
  });

  it("removes a layer from the middle", () => {
    const stack = new LayerStack();
    const closed: string[] = [];
    stack.push(() => closed.push("a"));
    const popB = stack.push(() => closed.push("b"));
    stack.push(() => closed.push("c"));
    popB();
    stack.closeTop();
    expect(closed).toEqual(["c"]);
  });
});
