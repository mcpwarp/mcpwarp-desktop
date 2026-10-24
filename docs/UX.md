# mcpwarp desktop — UX notes

## App bar and row actions

The app bar sits at the top of the window, above the page: solid `--paper`
background (the page grey, close to the macOS title bar) in light and dark, a
`--line` hairline below it, padding 10 px 14 px, two lines 8 px apart. Its
height follows its content; it writes the measured height into `--appbar-h`,
which sheets and the logs drawer use to open just below it.

Line 1, left: the status as plain text, not a button:
`● <tunnel word> · <account> · N of M online`. The account part shows only
when the account has a name; the count only while connected with at least
one server. The account truncates first at narrow widths. After it, when
they apply: "Reconnect" and the state's one-line explanation. Right:
"Staying awake" (only while held), then **Dashboard ↗** and **Settings**
(16 px outline gear + label).

Line 2 is the kill switch: **Stop all traffic** (outlined in the danger
colour) followed by "Your servers go offline for every app right away. You
stay signed in, and nothing is deleted." in muted text, which truncates
before the button does. While traffic is stopped it reads ○ "All traffic
stopped" with **Resume traffic** (primary) instead. Signed out, line 2 is
empty and the bar is one line.

Header buttons (Dashboard, Settings, Stop, Reconnect) share one style: 32 px
tall, 13 px text, 12 px side padding, white `--surface` fill and a
`--line-strong` border. Resume traffic is the same size in the primary
colours.

| State | Line 1 | Line 2 |
|---|---|---|
| Connected | ● green "Connected · anna · 1 of 2 online" | Stop all traffic + explanation |
| Connecting / Starting | ● amber, breathing | Stop all traffic + explanation |
| Reconnecting | ● amber "Reconnecting in 12 s" | Stop all traffic + explanation |
| Not connected / too old / device limit | ● red word, explanation; "Reconnect" when closed | Stop all traffic + explanation |
| Signed out | ● grey "Signed out" | — |
| Traffic stopped | ○ hollow red dot + account only (no word; line 2 says it) | ○ "All traffic stopped" + **Resume traffic** |

Keyboard: Tab order is Reconnect when shown, Dashboard, Settings, then Stop
or Resume. Stopping moves focus to Resume and resuming moves it back to
Stop. State changes are announced through a polite live region, without the
per-second countdown.

Words: the tunnel is "Connected"; a server is "Online", "Going online" while
the tunnel is on its way, or "Offline" when it is closed or signed out.
Nothing in a server row says "connect", so no row button reads as a tunnel
switch. The row's buttons are Pause or Resume, Logs, Settings (servers that
run here) and Remove. Client setup is help, not an action: a round 28 px
**?** button of its own, 8 px after the public-address pill on the same line
("How to add this server to Claude, ChatGPT or another app") opens "Add this
server to an AI app" (Claude, ChatGPT, Other). Opening it with Enter or Space
moves focus to its first control; a mouse open leaves focus on the button.
Esc (layer stack) or a click outside closes it, and focus goes back to the
button if it was inside. Only one row's popover is open at a time.
Strings live in `LABELS` and the status functions in `src/lib/words.ts`.

The window uses standard OS decorations, so the bar has no drag region.
