# hc-tui

**Run a dozen coding agents in one terminal and see at a glance which one is waiting for you.**

![hc-tui: two agents waiting, jumping to each, copying Claude's code block, switching themes](docs/demo.gif)

- **Who needs me?** Every agent in a tree (machine → workspace → tab → pane). The ones that finished their
  turn or wait for a permission light up (`your turn`, `needs you`); `ctrl+b a` jumps to the next one.
- **Copy code without broken lines.** Claude Code wraps long lines with real line breaks, so code copied
  from the screen comes out mangled. `ctrl+b y` copies the block exactly as Claude wrote it, read from its
  transcript, even from a pane on another computer.
- **All your machines.** Agents on your laptop, desktop and servers in one sidebar, over SSH or Tailscale,
  with predictive echo so typing stays snappy on slow links.
- **Mouse, themes, herdr keys.** Click, drag dividers, scroll history; Monokai, Dracula, Tokyo Night and
  more; the keyboard workflow of the classic herdr TUI.

hc-tui is an unofficial terminal UI for [herdr-core](https://github.com/herdrdev/herdr-core) (`hc`), the
runtime behind the Herdr desktop and iPhone apps, and shares their layout: split a pane here and it is
split on your phone too. [Download 1.0.4](https://github.com/BTL00/hc-tui/releases/latest) for Windows,
Linux or macOS.

> Not affiliated with the herdr project. Built because the herdr 0.9 terminal UI and the new
> herdr-core runtime don't talk to each other, and I wanted both: herdr's keyboard workflow in a
> terminal, and sessions I can also open from the Herdr desktop and iPhone apps.

```
┌ hc-tui ──────────────────────┐┌──────────────────────────────┬─────────────────────┐
│💻 laptop              this pc││ $ cargo test                 │ ● claude            │
│ api                 1 waiting││ running 9 tests              │ > review the diff   │
│ ▌● tab 1                     ││ test result: ok              │                     │
│   ├ ● review           claude││                              │                     │
│   └ ○ pwsh                   │├──────────────────────────────┴─────────────────────┤
│  ✓ docs             your turn││ PS C:\Users\me\app> npm run dev                    │
│💻 vps               connected││                                                    │
│ shop                         ││                                                    │
│  ▲ checkout         needs you││                                                    │
└──────────────────────────────┘└────────────────────────────────────────────────────┘
 PREFIX  api › tab 1  t5 ~/src/api               2 waiting · ctrl+b a  echo⚡ ctrl+b ? help
```


## What it does

- **Shared layout.** Workspaces, tabs and splits are read from and written to the same layout document the
  Herdr desktop app keeps in each machine's core (`herdr-app`). Split a pane in hc-tui and it is split in
  the desktop and phone apps too; rearrange in the app and hc-tui follows. Unknown fields are preserved,
  writes use the core's version check.
- **herdr keys.** Prefix `ctrl+b`, then the herdr defaults: `c` new tab, `v` / `-` split, `h/j/k/l` move,
  `H/J/K/L` swap, `z` zoom, `x` close, `r` resize, `n/p/1..9` tabs, `N/W/D` workspaces, `w` navigate,
  `g` goto, `b` sidebar, `q` detach. `ctrl+b ?` lists them all.
- **Every machine.** Machines added with `hc machine add` show up in the sidebar with their own workspaces;
  their terminals are attached through your local core.
- **Tree.** Machines (💻) → workspaces → tabs → panes; a tab with splits lists its panes, Enter on one focuses it.
- **Agent status.** Each tab and pane shows its state: `▲` blocked, `●` working, `✓` done, `○` idle.
  The goto picker (`ctrl+b g`) searches everything and filters with `b w i d a`, like herdr's.
- **Waiting for you.** An agent that finished its turn, got blocked or failed while you were looking elsewhere
  is highlighted (`your turn`, `needs you`), counted on its workspace and in the status line;
  `ctrl+b a` jumps to the next one. Focusing the pane clears it.
- **Predictive echo.** Printable keys show up immediately (underlined) and are reconciled with the
  program's real echo, mosh-style. It starts once the program has echoed a key on the line, so passwords
  stay hidden. Toggle with `ctrl+b e`, or start with `--no-predict`.
- **Mouse.** Click a tab or pane in the sidebar to go there, click a pane to focus it, drag a divider to
  resize, wheel to scroll a pane's history (typing jumps back down). Programs that use the mouse themselves
  (editors, htop) get the clicks and the wheel. `ctrl+b m` or `--no-mouse` turns it off so you can select
  text the usual way; in Windows Terminal, shift+drag selects even with the mouse on.
- **Copy exactly what Claude wrote.** Claude Code wraps long lines with real line breaks, so copying from the
  screen breaks code. `ctrl+b y` (or the `copy code` chip in the status line) lists the code blocks from
  Claude's last replies, read from its own transcript (`~/.claude/projects/...`, on whichever machine the
  pane runs), newest first with a preview; Enter or a click copies the exact text. `ctrl+b Y` copies the
  newest block at once. The clipboard is set with OSC 52, so it works over SSH too, and natively on Windows.
  Anywhere else, drag with the mouse to select inside one pane: it is copied on release, and lines the
  screen merely wrapped come out joined. In panes whose program uses the mouse itself (Claude Code,
  editors), the drag goes to the program; when it copies (OSC 52), hc-tui passes that on to the clipboard
  of the computer you are sitting at, even if the program runs on another machine. Alt+drag selects with
  hc-tui instead.
- **Paste images into Claude on another machine.** Claude Code takes images from the clipboard of the
  machine it runs on. In a Claude pane on another machine, alt+v (or ctrl+v) sends the image on *your*
  clipboard there (a file beside that terminal, removed with it) and pastes its path, so Claude attaches
  it; `ctrl+b i` does it in
  any pane. Without an image the key goes through as usual. Setting: "paste images".
- **Themes and settings.** `ctrl+b ,` opens settings: theme (Gruvbox Dark, Monokai, Dracula, Tokyo Night,
  Catppuccin Mocha, One Dark, Nord, Solarized Dark, or Terminal for your terminal's own colours), the gap
  between sidebar and panes, mouse, predictive echo, sidebar width, and whether programs may copy to
  your clipboard ("copy from apps"), "sync redraws" and "cursor" (below). Changes show at once and are saved
  to `%APPDATA%\hc-tui\settings.json` (`~/.config/hc-tui/settings.json` elsewhere). Themes also recolour
  the default and 16 basic colours inside panes, like a terminal theme does.
- **No flicker.** Coding agents redraw their screen many times a second while they work. Claude Code marks
  each redraw (synchronized output); with "sync redraws" on, hc-tui shows only finished redraws, and
  sends its own frames to your terminal the same way. "cursor" picks how the pane's cursor is shown:
  `steady` (default) moves it only once it has stayed put for a moment, so it doesn't jump or blink;
  `instant` follows the program exactly; `off in agents` hides it in agent panes, which draw their own.
- **No odd strip at the edges.** With "paint edges" on, the part of your terminal window hc-tui cannot draw on
  (padding, scrollbar) takes the theme's background while it runs. Needs a terminal that knows OSC 11 and
  OSC 111; if yours keeps the colour after you quit, turn it off.
- **Unplaced terminals.** Terminals started with `hc run` that no layout shows are listed at the bottom
  of the sidebar; Enter puts one into a new tab.
- **Ephemeral sessions.** A terminal labelled `ephemeral=1` (`hc run --bg --label ephemeral=1 ...`, or
  herdr-mcp's `hc_run` with `ephemeral`) is a helper meant to end. It is listed under the machine it runs
  on, in no tab; Enter shows it on its own (`prefix n` goes back to your tab), and nothing is added to the
  layout. A tab still holding one after it ended loses it (and closes when nothing else is left).

## Install

You need [herdr-core](https://github.com/herdrdev/herdr-core) (`hc`) installed and its core running.

**Download** a build from [Releases](https://github.com/BTL00/hc-tui/releases/latest): Windows (x64, ARM64), Linux
(x64, ARM64, static) and macOS (Intel, Apple Silicon). Unpack it and put `hc-tui` somewhere on your `PATH`.

**Windows, with [Scoop](https://scoop.sh):**

```powershell
scoop install https://raw.githubusercontent.com/BTL00/hc-tui/main/packaging/scoop/hc-tui.json
```

**macOS and Linux, with [Homebrew](https://brew.sh):**

```sh
brew install btl00/tap/hc-tui
```

**Or build it** with Rust:

```sh
cargo install --git https://github.com/BTL00/hc-tui --tag v1.0.4
```

On Windows with the GNU toolchain, building needs `dlltool` on `PATH` (for example from
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw)); the MSVC toolchain works as is.

### Agents: load the hc skill

Agents in hc terminals are not inside the old herdr: `HERDR_ENV` is not set and there is no `herdr` command, so
the old herdr skill does nothing. Their address is `HC_TERMINAL_ID`, and the manual is `hc --skill`. Install the
skill from this repository in place of the herdr one, so Claude Code knows to load that manual:

```sh
cp -r skills/hc ~/.claude/skills/hc      # then remove ~/.claude/skills/herdr
```

## Use

```sh
hc-tui                      # sidebar + current tab
hc-tui --attach review      # open where that terminal is (or adopt it into a tab)
hc-tui --list               # print machines, workspaces and tabs, then exit
hc-tui --no-predict         # predictive echo off
hc-tui --no-mouse           # mouse off (select text natively)
```

`hc-tui` finds `hc` on `PATH`, then in `%LOCALAPPDATA%\Programs\herdr-core`; set `HC_TUI_HC` to override.

### Keys

| Keys | Action |
| --- | --- |
| `prefix c` | new tab (a shell in the focused pane's folder) |
| `prefix v` / `prefix -` | split right / down |
| `prefix h/j/k/l` | move between panes |
| `prefix H/J/K/L` | swap with the neighbouring pane |
| `prefix z` | zoom the focused pane |
| `prefix x` | close pane (ends its program; no question if it already exited) |
| `prefix r` | resize mode: `h/j/k/l`, any other key leaves |
| `prefix n` / `p` / `1..9` | next / previous / nth tab |
| `prefix T` / `X` | rename / close tab |
| `prefix N` / `W` / `D` | new / rename / close workspace. New: made on the machine you are on; Tab picks another |
| `prefix w` | workspace navigation: `j/k`, `←/→` between workspaces, Enter, Esc |
| `prefix g` | goto picker: `/` search, `b w i d a` filters, Enter |
| `prefix a` | jump to the next agent waiting for you |
| `prefix b` | toggle the sidebar |
| `prefix y` / `Y` | copy a code block Claude wrote: pick one / the newest |
| `prefix i` | paste the image on your clipboard (into Claude on another machine, alt+v does it too) |
| `prefix ,` | settings (theme, gap, mouse, echo, sidebar width, copy from apps, sync redraws, cursor, paste images, paint edges) |
| `prefix m` | toggle the mouse |
| `prefix e` | toggle predictive echo |
| `prefix q` | detach; everything keeps running |
| `prefix ctrl+b` | send `ctrl+b` to the program |

## How it works

hc-tui runs `hc connect` twice: one framed connection for calls and terminal streams
(`terminal.attach`), one plain connection for `events.subscribe`. Each visible pane is attached with its
own size and rendered through a local [vt100](https://crates.io/crates/vt100) screen; the core answers the
programs' display queries. Layout changes go through `doc.get` / `doc.set` on the `herdr-app` document.

## Limitations

- No keyboard copy mode; select with the mouse, or use `ctrl+b y` for Claude's code blocks.
- Stacks and floating blocks from custom Herdr layouts are shown (the active child) but not editable.
- The vt100 emulator covers what shells and coding agents use; exotic sequences and graphics are ignored.

## Privacy

hc-tui has no telemetry and sends nothing to its publisher. What it reads and where it goes is in
[PRIVACY.md](PRIVACY.md).

## License

Apache-2.0. Includes code adapted from herdr-core, herdr-app and herdr (Apache-2.0); see [NOTICE](NOTICE).
