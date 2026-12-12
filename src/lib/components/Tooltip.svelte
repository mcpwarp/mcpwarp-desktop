<script lang="ts" module>
  // One tooltip at a time. Moving along a row of them shouldn't wait out the delay each time.
  let current: (() => void) | null = null;
  let warmUntil = 0;

  // Focus only shows a tooltip when it came from the keyboard: focus handed back
  // after a click (closing the logs drawer, Keep) shouldn't pop one up.
  let keyboard = false;
  if (typeof document !== "undefined") {
    // Not chords: coming back with Cmd-Tab refocuses the last button.
    document.addEventListener(
      "keydown",
      (e) => {
        if (!e.metaKey && !e.ctrlKey && !e.altKey) keyboard = true;
      },
      true,
    );
    document.addEventListener("pointerdown", () => (keyboard = false), true);
  }
</script>

<script lang="ts">
  import type { Snippet } from "svelte";
  import { app } from "$lib/state.svelte";

  let {
    text,
    children,
  }: {
    text: string;
    /** The trigger; put the id it gets on its `aria-describedby`. */
    children: Snippet<[string]>;
  } = $props();

  const id = $props.id();
  let open = $state(false);
  // Pressed or dismissed with Esc: stays hidden until the pointer or focus leaves.
  let quiet = $state(false);
  // Open while either holds; a pointer brushing past doesn't close a keyboard-opened tip.
  let hovered = false;
  let focused = false;
  let wrap: HTMLElement | undefined = $state();
  let tip: HTMLElement | undefined = $state();
  let left = $state(0);
  let top = $state(0);
  let showTimer: ReturnType<typeof setTimeout> | undefined;
  let hideTimer: ReturnType<typeof setTimeout> | undefined;

  function show(delay: number) {
    clearTimeout(hideTimer);
    if (open || quiet) return;
    clearTimeout(showTimer);
    if (current || Date.now() < warmUntil) openNow();
    else showTimer = setTimeout(openNow, delay);
  }

  function openNow() {
    if (current !== close) current?.();
    current = close;
    open = true;
  }

  function close() {
    clearTimeout(showTimer);
    clearTimeout(hideTimer);
    if (!open) return;
    open = false;
    if (current === close) current = null;
    warmUntil = Date.now() + 300;
  }

  function hide(delay: number) {
    clearTimeout(showTimer);
    clearTimeout(hideTimer);
    hideTimer = setTimeout(close, delay);
  }

  function dismiss() {
    quiet = true;
    close();
  }

  $effect(() => () => {
    clearTimeout(showTimer);
    clearTimeout(hideTimer);
    if (current === close) current = null;
  });

  $effect(() => {
    if (!open) return;
    const pop = app.layer(dismiss);
    window.addEventListener("scroll", dismiss, true);
    window.addEventListener("resize", dismiss);
    return () => {
      pop();
      window.removeEventListener("scroll", dismiss, true);
      window.removeEventListener("resize", dismiss);
    };
  });

  // Above the trigger, below it if it would cover the app bar; kept inside the window.
  $effect(() => {
    void text;
    if (!open || !wrap || !tip) return;
    const r = wrap.getBoundingClientRect();
    const t = tip.getBoundingClientRect();
    const m = 8;
    const ceiling = parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--appbar-h")) || 0;
    top = r.top - t.height - 6 - m < ceiling ? r.bottom + 6 : r.top - t.height - 6;
    left = Math.max(m, Math.min(r.left + r.width / 2 - t.width / 2, window.innerWidth - t.width - m));
  });

  function onfocusin() {
    // Focus from a click doesn't hold the tip open, or hovering it again would pin it.
    focused = keyboard;
    if (focused) show(0);
  }
</script>

<!-- Listens on a wrapper: disabled buttons get no pointer events of their own. -->
<span
  class="tip"
  role="presentation"
  bind:this={wrap}
  onpointerenter={() => {
    hovered = true;
    show(400);
  }}
  onpointerleave={() => {
    hovered = false;
    quiet = false;
    if (!focused) hide(120);
  }}
  onpointerdown={dismiss}
  {onfocusin}
  onfocusout={() => {
    focused = false;
    quiet = false;
    if (!hovered) close();
  }}
>
  {@render children(id)}
  <span {id} class="bubble" role="tooltip" hidden={!open} bind:this={tip} style:left="{left}px" style:top="{top}px">
    {text}
  </span>
</span>

<style>
  .tip {
    display: inline-flex;
    flex: none;
  }
  .tip > :global(:disabled) {
    pointer-events: none;
  }
  /* Fixed, so the scrolling list never clips it. */
  .bubble {
    position: fixed;
    z-index: 30;
    max-width: 240px;
    width: max-content;
    padding: 5px 8px;
    border-radius: var(--r-sm);
    background: var(--ink);
    color: var(--paper);
    box-shadow: var(--shadow);
    font-size: 12px;
    font-weight: 400;
    line-height: 1.35;
    white-space: normal;
  }
</style>
