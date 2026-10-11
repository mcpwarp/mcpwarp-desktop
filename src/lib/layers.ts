// What Esc closes: the most recently opened sheet, drawer, menu, inline
// confirmation or sign-in step. One window keydown handler asks the stack;
// components push on open and pop on close.

export class LayerStack {
  #layers: { close: () => void }[] = [];

  /** Adds a layer; the returned function removes it (safe to call twice). */
  push(close: () => void): () => void {
    const layer = { close };
    this.#layers.push(layer);
    return () => {
      const i = this.#layers.indexOf(layer);
      if (i !== -1) this.#layers.splice(i, 1);
    };
  }

  get size(): number {
    return this.#layers.length;
  }

  /** Closes the top layer. Returns whether there was one. */
  closeTop(): boolean {
    const top = this.#layers.at(-1);
    if (!top) return false;
    top.close();
    return true;
  }
}
