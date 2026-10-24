# mcpwarp desktop — UX notes

## App bar and row actions

The app bar sits at the top of the window, above the page: solid `--paper`
background (the page grey, close to the macOS title bar) in light and dark, a
`--line` hairline below it, 52 px tall (`--appbar-h`). The pill, Settings and
Reconnect are white `--surface` elements on it, so they read as controls.

Left: the **status pill**, a button: `● <tunnel word> · <account> · N of M online ⌄`.
The account part shows only when the account has a name; the count only while
connected with at least one server. Next to it, inline when they apply:
"Resume traffic", "Reconnect", and the state's one-line explanation.
Right: "Staying awake" (only while held), then **Settings** (16 px gear +
label, a regular `.btn`), so it is findable by its name. Bar
buttons (Settings, Resume traffic, Reconnect) are 36 px tall with 14 px text.

| State | Pill | Inline in the bar |
|---|---|---|
| Connected | ● green "Connected · anna · 1 of 2 online" | — |
| Connecting / Starting | ● amber, breathing | — |
| Reconnecting | ● amber "Reconnecting in 12 s" | — |
| Not connected / too old / device limit | ● red word, red-tinted border | explanation; "Reconnect" when closed |
| Signed out | ● grey "Signed out" | — |
| Traffic stopped | ○ hollow red "All traffic stopped", red border and tint | **Resume traffic** (primary) |

Clicking the pill opens a popover: the account line ("Signed in as anna",
or how they signed in, or "Not signed in"), "Open dashboard ↗", and,
below a divider, "Stop all traffic" (outlined in the danger colour) with
"Your servers go offline for every app right away. You stay signed in, and
nothing is deleted." Stop is hidden while signed out or already stopped.
The kill switch can live behind a click; "everything is off" can't, so the
stopped state changes the pill itself and puts Resume in the bar.

Keyboard: Tab order is the pill, then Resume traffic or Reconnect when
shown, then Settings. Opening a popover with Enter or Space moves focus to
its first control; a mouse open leaves focus on the button. Esc (layer
stack) or a click outside closes it, and focus goes back to the button if it
was inside. Only one popover (pill or any row's) is open at a time.

Words: the tunnel is "Connected"; a server is "Online", "Going online" while
the tunnel is on its way, or "Offline" when it is closed or signed out.
Nothing in a server row says "connect", so no row button reads as a tunnel
switch. The row's buttons are Pause or Resume, Logs, Settings (servers that
run here) and Remove. Client setup is help, not an action: a round 28 px
**?** button of its own, 8 px after the public-address pill on the same line
("How to add this server to
Claude, ChatGPT or another app") opens "Add this server to an AI app"
(Claude, ChatGPT, Other) with the same popover rules as the status pill.
Strings live in `LABELS` and the status functions in `src/lib/words.ts`.

The window uses standard OS decorations, so the bar has no drag region.
