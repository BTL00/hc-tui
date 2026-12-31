# hc-tui privacy policy

Last updated: 31 December 2026. Applies to hc-tui 1.0.0 and later, published by BTL00 at
<https://github.com/BTL00/hc-tui>.

## In short

- hc-tui is a program you run on your own computer. It has no account, no server of its own, no telemetry,
  no crash reports, no advertising and no update check.
- **The publisher receives no data from it.**
- What it shows and moves stays between the computers you connected yourself, through
  [herdr-core](https://github.com/herdrdev/herdr-core) (`hc`), a separate program that hc-tui needs.

"Your core" below means the herdr-core running on your computer. "Another machine" means one you added to it
with `hc machine add`.

## What hc-tui reads, and where it goes

| Data | When | Where it goes | What hc-tui keeps |
| --- | --- | --- | --- |
| **Terminal contents**: what programs print and what you type | While hc-tui runs | Between hc-tui and your core, and through it to the machine the terminal runs on | In memory only, gone when hc-tui closes |
| **Terminal details**: titles, folders, program and agent names, status | While hc-tui runs | From your core, and through it from your other machines | In memory only |
| **Claude Code transcripts** (`~/.claude/projects/`) | Only when you copy a code block (`ctrl+b y`, `ctrl+b Y` or the `copy code` button) | For a session on this computer, read from disk. For a session on another machine, that machine sends back up to 600 lines with Claude's text and your prompts | In memory only. The files are never changed |
| **Clipboard, written** | When you copy a block or a selection, or when a program in a pane copies something and "copy from apps" is on | To the clipboard of the computer you sit at, through your terminal (OSC 52) and on Windows also directly | Nothing |
| **Clipboard images, read** | Only when you press an image paste key: `ctrl+b i` anywhere, or `alt+v` / `ctrl+v` in an agent's pane on another machine while "paste images" is on | The image (at most 8 MB) goes to the machine that terminal runs on, and its file path is pasted into the terminal | Nothing. The core on that machine stores the file, see below |
| **Layout**: names of workspaces and tabs, splits, which terminal is where | When you change it | To the layout document (`herdr-app`) in the core of the machine it belongs to. The Herdr desktop and phone apps read the same document | Nothing. The core stores it |
| **Machines**: names, connection state, home folder | While hc-tui runs | From your core. The home folder is asked for when you open a new workspace or tab on another machine | In memory only |

Programs you run inside hc-tui, such as Claude Code, have their own privacy policies. When you paste an image or
text into one, that program decides what happens next, which can include sending it to its provider.

## What is stored, and how to delete it

- **Settings**: theme, sidebar width and switches, in `%APPDATA%\hc-tui\settings.json` on Windows and
  `~/.config/hc-tui/settings.json` elsewhere. Contains nothing about your work. Delete the file to remove them.
- **Pasted images**: a file beside the terminal, kept by the core of the machine it was sent to. The core removes
  it with the terminal's record. Remove the terminal to delete it sooner.
- **Layout**: kept by herdr-core on each machine. Closing a workspace or tab removes it from the document.
- **Your clipboard**: what you copied stays there, and in your system's clipboard history if you use one, until
  you replace or clear it.

Uninstalling hc-tui does not remove the settings file, or anything herdr-core or other programs store.

## Transport and security

hc-tui opens no network connection and listens on no port. It starts `hc connect` on your computer and talks to it
through local pipes. Connections to other machines are made by herdr-core, over the route you set up there, for
example SSH, and are protected by that route. hc-tui does not ask for, see or store the passwords and keys used
for them.

hc-tui adds no encryption to the settings file. Your account's file permissions protect it.

## Other services

The publisher uses no processors or analytics services for hc-tui. You may use these on your own terms:

- **herdr-core** and the Herdr apps, by the herdr project.
- **GitHub, winget, Scoop or Homebrew**, when you download or update hc-tui. They see the download, as with any
  other package. The publisher sees only totals, such as the number of downloads of a release.
- **GitHub issues**, if you write one. It is public. Please leave private terminal contents out of it.

## Your controls

- In settings (`ctrl+b ,`): "copy from apps" stops programs from writing to your clipboard, and "paste images"
  stops `alt+v` and `ctrl+v` from sending images.
- hc-tui reads transcripts and clipboard images only on the keys listed above.
- `hc machine rm <name>` makes your core forget a machine, after which hc-tui has no access to it.
- Closing hc-tui ends all its access. Your terminals keep running in herdr-core.

Since the publisher holds no data about you, there is nothing for the publisher to hand over, correct or delete.

## Changes and questions

Changes are made in this file, and its
[history](https://github.com/BTL00/hc-tui/commits/main/PRIVACY.md) shows every version. If a future version of
hc-tui ever collected data, this policy would say so before that version is released.

Questions: <https://github.com/BTL00/hc-tui/issues>
