// Adding a program on this computer: check it, let the user confirm exactly
// that, then add it. Shared by the form and the sheet's footer.

import { api, errorText, type ProgramCheck, type TargetInput } from "./api";

/** Longer than a double click: Windows allows 900 ms at most. */
export const HOLD_MS = 1000;

interface Request {
  name: string;
  target: Extract<TargetInput, { type: "stdio" }>;
}

export class ProgramFlow {
  /** What is being confirmed, and what `add` sends: the form may change, this doesn't. */
  request = $state.raw<Request | null>(null);
  /** What it will run; `null` while the form shows. */
  check = $state.raw<ProgramCheck | null>(null);
  /** Checking, or adding. */
  busy = $state(false);
  error = $state<string | null>(null);
  /** The confirmation was scrolled past everything that will run. */
  seen = $state(false);
  /** The buttons just changed under the pointer: a second click isn't meant for them. */
  held = $state(false);
  #timer: ReturnType<typeof setTimeout> | undefined;

  get canAdd(): boolean {
    return this.check !== null && this.seen && !this.held && !this.busy;
  }

  async review(name: string, target: Request["target"]): Promise<void> {
    if (this.busy || this.held || this.check) return;
    this.busy = true;
    this.error = null;
    try {
      const check = await api.programCheck(target.command, target.args ?? [], target.cwd ?? "");
      this.request = { name, target };
      this.#show(check);
    } catch (err) {
      this.error = errorText(err);
    } finally {
      this.busy = false;
    }
  }

  back(): void {
    if (!this.busy) this.#show(null);
  }

  /** Whether it was added; if not, the form shows again with the error. */
  async add(): Promise<boolean> {
    if (!this.canAdd || !this.request) return false;
    this.busy = true;
    try {
      await api.serverAdd(this.request.name, this.request.target);
      return true;
    } catch (err) {
      this.error = errorText(err);
      this.#show(null);
      return false;
    } finally {
      this.busy = false;
    }
  }

  #show(check: ProgramCheck | null) {
    this.check = check;
    this.seen = false;
    this.held = true;
    clearTimeout(this.#timer);
    this.#timer = setTimeout(() => (this.held = false), HOLD_MS);
  }
}
