---
name: hc
description: "Control herdr-core (hc): persistent terminals for programs and coding agents, shown in hc-tui and the Herdr apps. Use only when the user explicitly mentions hc, herdr-core, hc-tui or Herdr, or asks to start, read, message or wait on another terminal or agent there. Do not use merely because a task could benefit from a background terminal or delegation. Requires HC_TERMINAL_ID."
---

# hc (herdr-core)

`hc` runs programs and coding agents in terminals that stay alive. hc-tui and
the Herdr desktop and phone apps show those terminals. It is not `herdr`, the
older terminal multiplexer: there is no `herdr` command and no `HERDR_ENV`.

Before any control command, check that you run inside an hc terminal:

```bash
test -n "${HC_TERMINAL_ID:-}"
```

PowerShell: `if ($env:HC_TERMINAL_ID) { ... }`. If it is empty, say that you are
not running inside hc and stop.

## Read the manual of the installed version

The installed binary is the authority. Read its manual before acting:

```bash
hc --skill          # terminals, agents, messages, waiting, other machines, files
hc --help           # the command list; hc <command> --help for exact arguments
```

Follow that manual; it replaces anything you remember about `herdr`.

To change what the person sees (spaces, tabs, splits), read
`herdr-app --skill` when `herdr-app` is installed. `hc` itself does not arrange
windows; hc-tui and the apps share one layout.

## Rules that hold in every version

- `$HC_TERMINAL_ID` is your own address. Terminals you start are your children.
- Start agents with `hc run --bg --name <name> ...`; wait with `hc wait`, never
  with sleep or polling.
- Only kill or remove terminals you started. `hc ls` also lists the user's
  other work.
- Never run `hc server stop` or `hc server restart` unless the user asks: it
  affects every terminal. Experiments use their own `HC_SESSION`.

## Ephemeral sessions

For a quick non-interactive command or check whose output you just need back,
use `hc exec [--on <machine>] -- <program> <args>` — no terminal is created.

For a longer-lived or interactive session meant to end when its job is done
(a helper agent, a watcher, a build you want to stream or steer, on this
machine or another), start an ephemeral session by labelling it `ephemeral=1`:

```bash
hc run --bg --label ephemeral=1 --name check-build --on vps -- <program> <args>
hc kill check-build && hc rm check-build   # as soon as its job is done
```

Omit `--rm` if you may need `hc read` after the command exits (with `--rm`, hc
removes the terminal as soon as its process exits). Finished unplaced terminals
are hidden in hc-tui and plain `hc ls`, and removed by `hc rm`.

hc-tui shows live ephemeral sessions under their machine, in no tab, and
removes a tab still holding one after it ended. Do not open spaces or tabs for
them (no `herdr-app do tab.new`). End and remove every ephemeral session you
started before you finish; leave everything else alone.
