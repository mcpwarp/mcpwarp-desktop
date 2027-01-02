# mcpwarp desktop — UX notes

## App bar, footer and row actions

The app bar sits at the top of the window, above the page: solid `--paper`
background (the page grey, close to the macOS title bar) in light and dark, a
`--line` hairline below it, padding 10 px 14 px, one line. It writes its
measured height into `--appbar-h`, which sheets and the logs drawer use to
open just below it.

Left: the status as plain text, not a button:
`● <tunnel word> · <account> · N of M online`. The account part shows only
when the account has a name; the count only while connected with at least
one server. Only the account truncates at narrow widths; nothing wraps.
After it, when they apply: "Reconnect", **Sign out** (while signed in), and
the state's one-line explanation. Right: **Update available: 0.2.0**
(only when a newer release is out; opens the update dialog below, or, with
an ↗, the release page where mcpwarp can't replace itself), "Staying awake"
(only while held), then **Dashboard ↗**, **Docs ↗** and **Settings** (16 px
outline gear + label). While the update button shows, the bar measures
itself and gives way one step at a time when the line is full, the
explanation is cut short, or the account is cut below its own 22ch cap:
the button reads **Update available**, then **Update**, then "Staying
awake" hides (the setting stays in Settings), then the button is a 16 px
up-arrow-in-circle icon.
Its accessible name ("Update available: 0.2.0") and tooltip stay the same
in every step. After that the account and the explanation truncate, as
before. Sign out is an account action, not a setting, so it lives in the
bar, and the Settings sheet has no Account section (Dashboard is in the
bar too). Sign out asks first in a small dialog centred in the window (a
`centered` Sheet: scrim, page behind inert): "Sign out of mcpwarp?" /
"Your servers stop until you sign in again." with **Cancel** and **Sign
out** (filled danger). Signing out closes the tunnel and stops every
server mcpwarp runs (packages and programs on this computer), without pausing
any: signing in starts the ones that aren't paused again. Focus starts on Cancel; Esc, the scrim or Cancel close it
and focus goes back to the Sign out button. This is in-app
rather than a system alert; the only system dialog is the file picker of
"Program on this computer".

The footer is the kill switch, at the bottom of the window: same solid
`--paper`, a `--line` hairline above it, padding 10 px 14 px (about 52 px).
It shows **Stop all traffic** (outlined in the danger colour) followed by
"Your servers go offline for every app right away. You stay signed in, and
nothing is deleted." in muted text, which truncates before the button does.
While traffic is stopped it reads ○ "All traffic stopped" with **Resume
traffic** (primary) instead. Signed out, there is no footer. It writes its
height into `--footer-h` (0 when hidden), so sheets and the logs drawer stop
above it.

Header and footer buttons (Reconnect, Sign out, Update, Dashboard,
Settings, Stop) share one style: 32 px tall, 13 px text, 12 px side
padding, white `--surface` fill and a `--line-strong` border. Resume
traffic is the same size in the primary colours. Update is tinted so it
stands out without competing with **Add server**, the page's one primary
action: `--warp-soft` fill, a 45 % `--warp` border and `--warp` text, arrow
and icon; on hover the fill takes 6 % more `--warp` and the border goes
solid.

| State | App bar | Footer |
|---|---|---|
| Connected | ● green "Connected · anna · 1 of 2 online" | Stop all traffic + explanation |
| Connecting / Starting | ● amber, breathing | Stop all traffic + explanation |
| Reconnecting | ● amber "Reconnecting in 12 s" | Stop all traffic + explanation |
| Not connected / too old / device limit | ● red word, explanation; "Reconnect" when closed | Stop all traffic + explanation |
| Signed out | ● grey "Signed out", no Sign out | — |
| Traffic stopped | ○ hollow red "All traffic stopped · anna" | ○ "All traffic stopped" + **Resume traffic** |

Keyboard: Tab order is Reconnect when shown, Sign out, Dashboard, Settings,
the page, then Stop or Resume. Stopping moves focus to Resume and resuming
moves it back to Stop. State changes are announced through a polite live
region in the bar, without the per-second countdown.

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
A running stdio server's address line names its MCP version after the
local label, `MCP v1` or `MCP v2`, once a first app has connected (at once if
the MCP version is set by hand); these are the only
protocol names on screen. The label's tooltip and the server's Settings give
the dated form (`MCP v2 (2026-07-28)`, `MCP v1 (2025-11-25 and earlier)`).
Strings live in `LABELS` and the status functions in `src/lib/words.ts`.

The window uses standard OS decorations, so the bar has no drag region.

## Updating

A centred dialog like Sign out's; the texts are in `updateWords` and
`updateDialog` in `src/lib/words.ts`.

| State | Dialog | Buttons |
|---|---|---|
| Ask | "Update mcpwarp to 0.1.6?", what happens to the servers, **What's new ↗** | Not now, **Install and restart** |
| Run from the DMG | "Move mcpwarp to Applications first" | Close |
| Downloading | "Updating mcpwarp", "12 of 64 MB", servers keep running | Cancel |
| Installing | "Updating mcpwarp", "mcpwarp will open again by itself." | none |
| Failed | "The update wasn't installed", why, "mcpwarp 0.1.5 keeps running." | Close |

Nothing is downloaded before **Install and restart**. Focus starts on the
button that changes nothing. Esc does what that button does, and nothing
while installing; the scrim closes only the question and a failure, so a
stray click doesn't stop a download. For the first second of each step
(`HOLD_MS`, as in "Program on this computer") the button of the new step and
the scrim do nothing, so a double click on **Install and restart** doesn't hit
**Cancel**. A window opened again during an update
shows the dialog in its current state. Steps are announced through a polite
live region, without the megabytes.

Only the "Something went wrong." failure links to the download page. A failed
safety check never does: whoever changed the file could have changed that
page too.

When the previous version starts again after an update (Windows didn't start the
installer, or it ended before it replaced the program), a banner says so:
"mcpwarp wasn't updated to 0.1.6. You still have 0.1.5, and your servers are
starting as usual." An installer that stops halfway may leave no mcpwarp that
starts, so nothing of ours can say anything then: the installer shows its own
error, and running the setup.exe again repairs it.

## Program on this computer

The form: **Program or command** with **Choose…** (the system's file picker),
**More arguments** (one per line), **Keys and tokens**, More options
(**Folder it starts in** and how it talks to mcpwarp) and **Name**. A JSON
setup pasted into the first field fills in the rest, also with a Markdown
fence, comments or trailing commas, or only its `"name": {…}` part; with
several servers in it the user picks one first. Choosing a `.bat` or `.cmd`
also fills in its folder. What's wrong with the program shows under the first
field, and Continue refuses an argument that is still a `<placeholder>`, and
VS Code's `${input:…}` in an argument or a setting.

Continue leads to "Run this program?", once, when adding: the program, every
argument on its own line, the folder and the settings, exactly as they will
run (`~` and `%NAME%` filled in, hidden characters as codes like `[U+202E]`),
with values hidden behind **Show**. Settings that change what runs (`PATH`,
`NODE_OPTIONS`, `LD_PRELOAD`, `DYLD_*`, `npm_config_registry`,
`UV_INDEX_URL` and the like) show at once, with only a login in a URL hidden
(`https://••••@host`); the list is `changesWhatRuns` in
`src/lib/command.ts`. How it talks to mcpwarp (web server mode, its port and
path) isn't shown. A bare name says "Looked up when it starts." or that
mcpwarp's built-in copy runs. Back keeps the form as it was, and what was
confirmed is exactly what is added.

Nothing starts by accident: focus starts on **Back**, and for the first
second after the form and the confirmation swap, **Run and add**, Continue
and Cancel are off, so the second click of a double click does nothing
(`src/lib/program.svelte.ts`). The scrim doesn't close the confirmation.
While part of what will run is below the fold, **More below ↓** shows and
**Run and add** stays off.
