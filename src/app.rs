//! State and actions. Workspaces, tabs and splits live in the Herdr app's
//! layout document on each machine's core (`layout.rs`), so hc-tui, the Herdr
//! desktop app and the iPhone app all show the same arrangement.

use crate::feed::{self, Feed, Health};
use crate::hc::{self, Conn, Incoming};
use crate::keys::{self, Action, Dir, Key};
use crate::layout;
use crate::predict::Predictor;
use crate::settings::{self, Settings};
use anyhow::Result;
use ratatui::layout::Rect;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Lines each pane keeps for the mouse wheel, and how many to fetch on attach.
const SCROLLBACK: usize = 5000;
const HISTORY: usize = 500;
/// Clipboard requests in the first moments after attaching are history being
/// replayed, not something the program just copied.
const ATTACH_QUIET_MS: u64 = 1500;
/// Larger clipboard requests from a program are ignored.
const CLIP_MAX: usize = 1 << 20;
/// Typing into a pane that is still attaching is kept for it, up to this much.
const QUEUED_MAX: usize = 64 << 10;
/// A pane attaching for longer than this says so.
pub const ATTACH_NOTE_AFTER: Duration = Duration::from_millis(400);

/// Catches OSC 52 ("put this on the clipboard") from a pane's program, so it
/// can be passed on to the clipboard of the machine you are looking at, as
/// tmux does with `set-clipboard on`. Reading the clipboard is never allowed.
#[derive(Default)]
pub struct Clip {
    pub pending: Option<Vec<u8>>,
    /// The kitty keyboard flags the program asked for (a stack; the last one
    /// counts). Not empty and not 0: it wants keys like ctrl+enter as `CSI u`.
    pub keyboard: Vec<u16>,
}

impl Clip {
    pub fn wants_csi_u(&self) -> bool {
        self.keyboard.last().is_some_and(|&f| f != 0)
    }
}

impl vt100::Callbacks for Clip {
    /// The kitty keyboard protocol: `CSI > f u` pushes flags, `CSI < n u` pops,
    /// `CSI = f ; m u` changes the current ones.
    fn unhandled_csi(
        &mut self,
        _: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if c != 'u' {
            return;
        }
        let param = |i: usize| params.get(i).and_then(|p| p.first()).copied();
        match i1 {
            Some(b'>') => {
                if self.keyboard.len() < 32 {
                    self.keyboard.push(param(0).unwrap_or(0));
                }
            }
            Some(b'<') => {
                let n = usize::from(param(0).unwrap_or(1).max(1));
                let keep = self.keyboard.len().saturating_sub(n);
                self.keyboard.truncate(keep);
            }
            Some(b'=') => {
                let flags = param(0).unwrap_or(0);
                let old = self.keyboard.pop().unwrap_or(0);
                self.keyboard.push(match param(1).unwrap_or(1) {
                    2 => old | flags,
                    3 => old & !flags,
                    _ => flags,
                });
            }
            _ => {}
        }
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, _ty: &[u8], data: &[u8]) {
        if data != b"?" && data.len() <= CLIP_MAX * 4 / 3 + 4 {
            self.pending = Some(crate::copy::b64decode(&String::from_utf8_lossy(data)));
        }
    }
}

pub fn nz(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n.max(1)).unwrap_or(std::num::NonZeroU16::MIN)
}

/// A RESIZE frame's payload: cols, rows.
fn resize_payload((cols, rows): (u16, u16)) -> Vec<u8> {
    let mut b = cols.to_le_bytes().to_vec();
    b.extend(rows.to_le_bytes());
    b
}

/// `t7` on machine `vps` is `vps/t7`; on this machine just `t7`.
pub fn qualify(on: &Option<String>, id: &str) -> String {
    match on {
        Some(m) => format!("{m}/{id}"),
        None => id.to_string(),
    }
}

fn unqualify<'a>(on: &Option<String>, address: &'a str) -> &'a str {
    match on {
        Some(m) => address
            .strip_prefix(m.as_str())
            .and_then(|s| s.strip_prefix('/'))
            .unwrap_or(address),
        None => address,
    }
}

/// The label that marks an ephemeral session (`hc run --label ephemeral=1`).
pub const EPHEMERAL_LABEL: &str = "ephemeral";

fn is_ephemeral(labels: &Value) -> bool {
    matches!(labels[EPHEMERAL_LABEL].as_str(), Some("1" | "true" | "yes"))
}

#[derive(Clone, Debug)]
pub struct Term {
    pub address: String,
    pub on: Option<String>,
    pub name: Option<String>,
    pub title: String,
    pub cwd: String,
    pub status: String,
    pub app: String,
    pub live: bool,
    /// Started as an ephemeral session (label `ephemeral=1`): a helper meant
    /// to end. Shown in its machine's ephemeral group, never put in a tab.
    pub ephemeral: bool,
}

impl Term {
    fn from_json(v: &Value) -> Term {
        let address = v["address"].as_str().unwrap_or("").to_string();
        let on = address.split_once('/').map(|(m, _)| m.to_string());
        Term {
            on,
            name: v["name"].as_str().map(str::to_string),
            title: v["title"].as_str().unwrap_or("").to_string(),
            cwd: v["cwd"].as_str().unwrap_or("").to_string(),
            status: v["status"]["state"].as_str().unwrap_or("").to_string(),
            app: v["status"]["app"].as_str().unwrap_or("").to_string(),
            live: v["state"].as_str() != Some("finished"),
            ephemeral: is_ephemeral(&v["labels"]),
            address,
        }
    }

    pub fn display(&self) -> String {
        if let Some(n) = &self.name {
            return n.clone();
        }
        if !self.title.is_empty() {
            return self.title.clone();
        }
        self.address.clone()
    }
}

#[derive(Clone, Debug)]
pub struct Tab {
    pub id: String,
    pub name: String,
    pub root: Value,
    /// Qualified addresses in reading order.
    pub terminals: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Space {
    pub on: Option<String>,
    pub id: String,
    pub name: String,
    pub folder: String,
    pub tabs: Vec<Tab>,
}

impl Space {
    pub fn label(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        let base = self
            .folder
            .trim_end_matches(['\\', '/'])
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("");
        if base.is_empty() {
            "workspace".into()
        } else {
            base.to_string()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabRef {
    pub on: Option<String>,
    pub space: String,
    pub tab: String,
}

#[derive(Clone, Debug)]
pub enum Row {
    Machine(String, String),
    Space(usize),
    Tab(usize, usize),
    /// (space, tab, index into the tab's terminals); only for tabs with splits.
    Pane(usize, usize, usize),
    LooseHeader,
    /// An unplaced live terminal (index into `terms`), in the unplaced group
    /// or, when ephemeral, in its machine's ephemeral group.
    Loose(usize),
    /// Over a machine's ephemeral sessions.
    EphemeralHeader,
    /// An empty line between groups.
    Gap,
    /// A thin line over a machine.
    Rule,
}

/// Text being (or just) selected with the mouse inside one pane; cells are
/// (row, col) on its screen as shown.
#[derive(Clone, Debug)]
pub struct Selection {
    pub address: String,
    pub rect: Rect,
    pub start: (u16, u16),
    pub end: (u16, u16),
    pub dragging: bool,
}

impl Selection {
    /// (first, last) cell in reading order.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        if self.start <= self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    pub fn covers(&self, row: u16, col: u16) -> bool {
        let (a, b) = self.ordered();
        (row, col) >= a && (row, col) <= b
    }
}

pub struct Pane {
    /// Its attach stream; None while the attach is still on its way.
    pub channel: Option<u32>,
    pub parser: vt100::Parser<Clip>,
    /// Clipboard requests before this moment are the history replayed on attach.
    pub live_from: Instant,
    pub size: (u16, u16),
    pub ended: Option<String>,
    /// The attach call out now: its id, the size it asked for, when it went.
    attaching: Option<(u64, (u16, u16), Instant)>,
    /// What you typed while it was attaching, sent once it is.
    queued: Vec<u8>,
    /// Output of a redraw still in progress (after `ESC[?2026h`), not shown yet.
    held: Vec<u8>,
    held_since: Option<Instant>,
    /// The last bytes given to the parser, to find marks split across reads.
    tail: Vec<u8>,
}

/// Synchronized output (DEC mode 2026): programs wrap a redraw in these.
const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";
/// Typing after this long says again that this window uses the pane.
const FOCUS_AGAIN: Duration = Duration::from_secs(2);
/// A redraw that hasn't ended by then is shown anyway, like terminals do.
pub const SYNC_MAX: Duration = Duration::from_millis(150);
const HELD_MAX: usize = 1 << 20;

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

impl Pane {
    fn new(parser: vt100::Parser<Clip>, size: (u16, u16)) -> Pane {
        Pane {
            channel: None,
            parser,
            live_from: Instant::now() + Duration::from_millis(ATTACH_QUIET_MS),
            size,
            ended: None,
            attaching: None,
            queued: Vec::new(),
            held: Vec::new(),
            held_since: None,
            tail: Vec::new(),
        }
    }

    /// Attached and not ended: the channel frames can go on.
    pub fn live_channel(&self) -> Option<u32> {
        self.ended.is_none().then_some(self.channel).flatten()
    }

    /// How long its attach has been on its way.
    pub fn attaching_for(&self) -> Option<Duration> {
        self.attaching.map(|(_, _, at)| at.elapsed())
    }

    /// Program output to the screen. With `sync`, a redraw the program marked
    /// (synchronized output) is held until it ends and then applied at once, so
    /// a half-drawn screen, and the cursor wandering through it, is never shown.
    pub fn feed(&mut self, data: &[u8], sync: bool) {
        if !sync {
            self.release();
            self.apply(data);
            return;
        }
        let mut data = data.to_vec();
        loop {
            if self.held_since.is_some() {
                let from = self.held.len().saturating_sub(SYNC_END.len() - 1);
                self.held.extend_from_slice(&data);
                let Some(at) = find(&self.held[from..], SYNC_END) else {
                    if self.held.len() > HELD_MAX {
                        self.release();
                    }
                    return;
                };
                let end = from + at + SYNC_END.len();
                let mut held = std::mem::take(&mut self.held);
                data = held.split_off(end);
                self.held_since = None;
                self.apply(&held);
            } else {
                let mut probe = self.tail.clone();
                let carried = probe.len();
                probe.extend_from_slice(&data);
                let Some(at) = find(&probe, SYNC_BEGIN) else {
                    self.apply(&data);
                    return;
                };
                let end = at + SYNC_BEGIN.len() - carried;
                let rest = data.split_off(end);
                self.apply(&data);
                self.held_since = Some(Instant::now());
                data = rest;
            }
        }
    }

    /// Shows a held redraw now: it ended, took too long, or syncing was turned off.
    pub fn release(&mut self) {
        self.held_since = None;
        let held = std::mem::take(&mut self.held);
        self.apply(&held);
    }

    /// When a held redraw is due to be shown even if it hasn't ended.
    pub fn held_until(&self) -> Option<Instant> {
        self.held_since.map(|t| t + SYNC_MAX)
    }

    fn apply(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.parser.process(bytes);
        self.tail.extend_from_slice(bytes);
        let cut = self.tail.len().saturating_sub(SYNC_BEGIN.len() - 1);
        self.tail.drain(..cut);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prompt {
    RenameTab,
    /// The machine it will be made on (None: this one).
    NewWorkspace(Option<String>),
    RenameWorkspace,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum Confirm {
    ClosePane(String),
    CloseTab(TabRef),
    CloseWorkspace(Option<String>, String),
}

/// One thing the copy picker offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyItem {
    pub label: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Prefix,
    Navigate,
    Resize,
    Picker {
        query: String,
        editing: bool,
        filter: Option<char>,
    },
    Help,
    Prompt(Prompt, String),
    Confirm(Confirm),
    Settings {
        cursor: usize,
    },
    Copy {
        items: Vec<CopyItem>,
        cursor: usize,
    },
}

pub struct App {
    pub conn: Conn,
    pub local: String,
    pub terms: Vec<Term>,
    pub machines: Vec<(String, String)>,
    pub spaces: Vec<Space>,
    pub loose: Vec<usize>,
    pub rows: Vec<Row>,
    pub current: Option<TabRef>,
    focus: HashMap<String, String>,
    pub zoomed: Option<String>,
    pub panes: HashMap<String, Pane>,
    pub placed: Vec<(String, Rect)>,
    pub dividers: Vec<layout::Divider>,
    tab_area: Rect,
    pub mode: Mode,
    pub sidebar: bool,
    pub predict: Predictor,
    pub message: Option<(String, Instant)>,
    pub quit: bool,
    pub nav_cursor: usize,
    pub picker_cursor: usize,
    /// Mouse reports on (ctrl+b m).
    pub mouse: bool,
    /// A divider being dragged and where the pointer is along its axis.
    pub drag: Option<(layout::Divider, u16)>,
    pub selection: Option<Selection>,
    /// Sidebar rows on screen and the list's scroll offset, as last drawn.
    pub sidebar_view: std::cell::Cell<(Rect, usize)>,
    /// The offset the wheel scrolled the sidebar to, kept while the active
    /// target (`sidebar_at`, as last drawn) stays the same.
    pub sidebar_scroll: std::cell::Cell<Option<usize>>,
    pub sidebar_at: std::cell::RefCell<SidebarAnchor>,
    /// Where the settings popup was drawn, for clicks.
    pub settings_view: std::cell::Cell<Rect>,
    pub settings: Settings,
    /// Where the copy picker and the status line's copy chip were drawn.
    pub copy_view: std::cell::Cell<Rect>,
    pub copy_chip: std::cell::Cell<Rect>,
    copy_pending: Option<bool>,
    /// An image paste asked for: the pane, and the key to send instead when
    /// the clipboard holds no image (None: asked with ctrl+b i).
    image_pending: Option<(String, Option<Vec<u8>>)>,
    /// The start of a mouse report whose rest has not arrived yet.
    pending: Vec<u8>,
    /// The terminal list, asked for in the background.
    list_feed: Feed,
    /// Each machine's layout (None: this one), asked for in the background.
    doc_feeds: HashMap<Option<String>, Feed>,
    /// Each machine's layout as last read: its version and value.
    docs: HashMap<Option<String>, (u64, Value)>,
    /// What each call out now is for.
    jobs: HashMap<u64, Job>,
    /// Machines the last list left out because they did not answer in time,
    /// and since when their terminals are not fresh.
    cut: HashMap<String, Instant>,
    /// When each machine's terminals last came in a list.
    seen: HashMap<String, Instant>,
    /// How long each machine took to answer last.
    latency: HashMap<String, Duration>,
    /// When events last changed a terminal's facts (newer than a list asked before).
    patched: HashMap<String, feed::Patched>,
    /// Terminals we spawned locally, kept if an older in-flight list replies first.
    spawned: HashMap<String, Instant>,
    /// Other machines' home folders, asked once each (see `home`).
    homes: HashMap<String, String>,
    /// `--attach`, waiting for the model to come in.
    pending_goto: Option<String>,
    /// Never attach panes (`--probe`: watch the model only, touch no terminal).
    pub no_attach: bool,
    /// Unplaced live ephemeral sessions (indexes into `terms`).
    pub ephemeral: Vec<usize>,
    /// The ephemeral session shown instead of the current tab, outside any tab.
    pub peek: Option<String>,
    /// Terminals seen as ephemeral; a tab still holding one after it ended is
    /// tidied up (`clean_ended_ephemeral`).
    ephemeral_known: HashSet<String>,
    /// Machines whose layout is being tidied now (call id, started at), or
    /// failed to be (and when).
    cleaning: HashMap<Option<String>, (u64, Instant)>,
    clean_failed: HashMap<Option<String>, Instant>,
    doc_errors: Vec<String>,
    /// Terminals that stopped (turn done, blocked, error) since you last looked.
    attention: HashSet<String>,
    last_status: HashMap<String, String>,
    /// Where the focused pane wants the cursor this frame (set while drawing):
    /// position, whether the pane runs a coding agent.
    pub cursor_want: std::cell::Cell<Option<((u16, u16), bool)>>,
    /// The steady-cursor state, kept between frames.
    pub cursor_track: std::cell::Cell<CursorTrack>,
    /// When you last typed into a pane; the cursor follows at once then.
    pub last_typed: Option<Instant>,
    /// The pane (its channel) this window last told the core it uses, and when.
    focus_claim: Option<(u32, Instant)>,
}

/// What the sidebar is currently highlighting: tab, focused pane, or peek.
/// Used to reset manual wheel scroll only when the user actually moves, not
/// when rows above shift due to background tree updates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SidebarAnchor {
    pub current: Option<TabRef>,
    pub focused: Option<String>,
    pub peek: Option<String>,
}

/// A cursor position is shown once it has held this long (cursor: steady).
pub const CURSOR_STEADY: Duration = Duration::from_millis(60);

/// What a call out to the core is for.
#[derive(Clone, Debug)]
enum Job {
    List,
    Machines,
    Doc(Option<String>),
    Attach(String),
    /// A layout written in the background: the machine and the value written.
    DocSet(Option<String>, Value),
}

/// Result of applying an edit to a layout document.
enum Edit {
    /// Changed the document; write it back.
    Applied,
    /// Target was found, but the edit is a valid no-op (e.g. resize floor).
    Noop,
    /// Target was not found in this copy; re-read from the core if cached.
    Missing,
}

#[derive(Clone, Copy, Debug)]
pub struct CursorTrack {
    pub want: Option<(u16, u16)>,
    pub since: Instant,
    pub shown: Option<(u16, u16)>,
}

/// States where the program has stopped and wants something from you.
pub fn wants_you(status: &str) -> bool {
    matches!(status, "done" | "blocked" | "error")
}

impl App {
    pub fn new(conn: Conn, predict: bool) -> App {
        let local = conn.hello["core"]["name"]
            .as_str()
            .unwrap_or("local")
            .to_string();
        App {
            conn,
            local,
            terms: Vec::new(),
            machines: Vec::new(),
            spaces: Vec::new(),
            loose: Vec::new(),
            rows: Vec::new(),
            current: None,
            focus: HashMap::new(),
            zoomed: None,
            panes: HashMap::new(),
            placed: Vec::new(),
            dividers: Vec::new(),
            tab_area: Rect::new(0, 0, 80, 24),
            mode: Mode::Normal,
            sidebar: true,
            predict: Predictor::new(predict),
            message: None,
            quit: false,
            nav_cursor: 0,
            picker_cursor: 0,
            mouse: true,
            drag: None,
            selection: None,
            sidebar_view: std::cell::Cell::new((Rect::default(), 0)),
            sidebar_scroll: std::cell::Cell::new(None),
            sidebar_at: std::cell::RefCell::new(SidebarAnchor::default()),
            settings_view: std::cell::Cell::new(Rect::default()),
            settings: Settings::default(),
            copy_view: std::cell::Cell::new(Rect::default()),
            copy_chip: std::cell::Cell::new(Rect::default()),
            copy_pending: None,
            image_pending: None,
            pending: Vec::new(),
            list_feed: Feed::default(),
            doc_feeds: HashMap::new(),
            docs: HashMap::new(),
            jobs: HashMap::new(),
            cut: HashMap::new(),
            seen: HashMap::new(),
            latency: HashMap::new(),
            patched: HashMap::new(),
            spawned: HashMap::new(),
            homes: HashMap::new(),
            pending_goto: None,
            no_attach: false,
            ephemeral: Vec::new(),
            peek: None,
            ephemeral_known: HashSet::new(),
            cleaning: HashMap::new(),
            clean_failed: HashMap::new(),
            doc_errors: Vec::new(),
            attention: HashSet::new(),
            last_status: HashMap::new(),
            cursor_want: std::cell::Cell::new(None),
            cursor_track: std::cell::Cell::new(CursorTrack {
                want: None,
                since: Instant::now(),
                shown: None,
            }),
            last_typed: None,
            focus_claim: None,
        }
    }

    /// Stopped and not looked at since: it is waiting for your input.
    pub fn waiting(&self, address: &str) -> bool {
        self.attention.contains(address)
    }

    /// Waiting terminals in sidebar order (placed ones first, then unplaced).
    pub fn waiting_list(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let placed = self
            .spaces
            .iter()
            .flat_map(|s| s.tabs.iter().flat_map(|t| t.terminals.iter()));
        let loose = self
            .ephemeral
            .iter()
            .chain(self.loose.iter())
            .map(|&i| &self.terms[i].address);
        for a in placed.chain(loose) {
            if self.waiting(a) && !out.contains(a) {
                out.push(a.clone());
            }
        }
        out
    }

    /// Marks terminals that just stopped, unless you are looking at them.
    fn track_attention(&mut self) {
        let focused = self.focused();
        let mut seen = HashMap::new();
        for t in &self.terms {
            let before = self.last_status.get(&t.address);
            let changed = before.is_none_or(|b| b != &t.status);
            if !t.live || !wants_you(&t.status) {
                self.attention.remove(&t.address);
            } else if changed && focused.as_deref() != Some(t.address.as_str()) {
                self.attention.insert(t.address.clone());
            }
            seen.insert(t.address.clone(), t.status.clone());
        }
        self.attention.retain(|a| seen.contains_key(a));
        self.last_status = seen;
    }

    pub fn say(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), Instant::now()));
    }

    fn report<T>(&mut self, r: Result<T>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                self.say(format!("{e:#}"));
                None
            }
        }
    }

    pub fn term(&self, address: &str) -> Option<&Term> {
        self.terms.iter().find(|t| t.address == address)
    }

    pub fn machine_name(&self, on: &Option<String>) -> String {
        on.clone().unwrap_or_else(|| self.local.clone())
    }

    // ----- model ----------------------------------------------------------

    pub fn tick(&mut self) {
        let now = Instant::now();
        let focused = self.focused();
        for (address, p) in self.panes.iter_mut() {
            if p.held_until().is_some_and(|t| now >= t) {
                p.release();
                if focused.as_deref() == Some(address.as_str()) {
                    self.predict.reconcile(p.parser.screen());
                }
            }
        }
        self.pump();
        if self
            .message
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(6))
        {
            self.message = None;
        }
    }

    /// How long the main loop may wait for input before something is due:
    /// a held redraw to show, a cursor that has now stayed put, a call to send.
    pub fn next_wake(&self) -> Duration {
        let now = Instant::now();
        let mut due = now + Duration::from_millis(100);
        for p in self.panes.values() {
            if let Some(t) = p.held_until() {
                due = due.min(t);
            }
            if let Some((_, _, at)) = p.attaching {
                due = due.min(at + feed::GIVE_UP);
            }
        }
        for (_, at) in self.cleaning.values() {
            due = due.min(*at + feed::GIVE_UP);
        }
        let t = self.cursor_track.get();
        if t.shown != t.want {
            due = due.min(t.since + CURSOR_STEADY);
        }
        for f in std::iter::once(&self.list_feed).chain(self.doc_feeds.values()) {
            if let Some(t) = f.wake() {
                due = due.min(t);
            }
        }
        due.saturating_duration_since(now)
            .max(Duration::from_millis(1))
    }

    // Nothing here waits for the core: the list and the layouts are asked for
    // with `call_async`, their answers arrive as `Incoming::Reply`, and until
    // then (or when a machine does not answer) the last ones stay shown.

    /// Asks for everything: the list, the machines, each machine's layout.
    pub fn start(&mut self) {
        let now = Instant::now();
        self.list_feed.want(now, Duration::ZERO);
        let id = self.conn.call_async("machine.list", json!({}));
        self.jobs.insert(id, Job::Machines);
        self.want_doc(None, Duration::ZERO);
        self.pump();
    }

    /// `start`, then waits until every answer is in (or `limit` passes), for
    /// `--list` and `--snapshot`, which have no event loop of their own.
    pub fn settle(&mut self, rx: &std::sync::mpsc::Receiver<Incoming>, limit: Duration) {
        self.start();
        let until = Instant::now() + limit;
        while Instant::now() < until {
            self.pump();
            if self.list_feed.settled() && self.doc_feeds.values().all(Feed::settled) {
                break;
            }
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(msg) => self.incoming(msg),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn want_list(&mut self) {
        self.list_feed.want(Instant::now(), feed::DEBOUNCE);
    }

    fn want_doc(&mut self, on: Option<String>, delay: Duration) {
        self.doc_feeds
            .entry(on)
            .or_default()
            .want(Instant::now(), delay);
    }

    /// Every machine's layout (the ones known to be connected).
    fn want_docs(&mut self) {
        let ons: Vec<Option<String>> = self.doc_feeds.keys().cloned().collect();
        for on in ons {
            self.want_doc(on, feed::DEBOUNCE);
        }
    }

    /// Sends the calls that are due, and expires timed-out async calls.
    fn pump(&mut self) {
        let now = Instant::now();
        let mut timed_out = false;
        if let Some(id) = self.list_feed.give_up(now) {
            self.jobs.remove(&id);
            self.conn.cancel_async(id);
            timed_out = true;
        }
        if self.list_feed.ready(now) {
            let id = self.conn.call_async("terminal.list", json!({}));
            self.jobs.insert(id, Job::List);
            self.list_feed.sent(id, now);
        }
        for (on, f) in self.doc_feeds.iter_mut() {
            if let Some(id) = f.give_up(now) {
                self.jobs.remove(&id);
                self.conn.cancel_async(id);
                if let (Some(m), Some(took)) = (on, f.took) {
                    self.latency.insert(m.clone(), took);
                }
                timed_out = true;
            }
            if f.ready(now) {
                let id = self
                    .conn
                    .call_async("doc.get", json!({"name": layout::DOC, "on": on}));
                self.jobs.insert(id, Job::Doc(on.clone()));
                f.sent(id, now);
            }
        }
        let expired_clean: Vec<(Option<String>, u64)> = self
            .cleaning
            .iter()
            .filter(|(_, (_, at))| now.duration_since(*at) >= feed::GIVE_UP)
            .map(|(on, (id, _))| (on.clone(), *id))
            .collect();
        for (on, id) in expired_clean {
            self.cleaning.remove(&on);
            self.jobs.remove(&id);
            self.conn.cancel_async(id);
            self.clean_failed.insert(on.clone(), now);
            self.want_doc(on, Duration::ZERO);
        }
        for (address, p) in self.panes.iter_mut() {
            if let Some((id, _, at)) = p.attaching
                && now.duration_since(at) >= feed::GIVE_UP
            {
                p.attaching = None;
                p.ended = Some("terminal.attach: no answer".into());
                self.jobs.remove(&id);
                self.conn.cancel_async(id);
                if let Some((m, _)) = address.split_once('/') {
                    self.latency.insert(m.to_string(), now.duration_since(at));
                }
            }
        }
        if timed_out {
            self.model_changed();
        }
    }

    /// An answer to a `call_async`.
    fn reply(&mut self, id: u64, result: Result<Value, String>) {
        let Some(job) = self.jobs.remove(&id) else {
            return;
        };
        let now = Instant::now();
        match job {
            Job::List => {
                let sent = self.list_feed.sent_at();
                let error = result.as_ref().err().cloned();
                if !self.list_feed.answered(id, now, error) {
                    return;
                }
                match result {
                    Ok(list) => self.apply_list(&list, sent.unwrap_or(now), now),
                    Err(e) => self.say(format!("terminal.list: {e}")),
                }
            }
            Job::Machines => {
                // Only until the first list comes: it names the machines too.
                if self.list_feed.fresh.is_none()
                    && let Ok(r) = result
                {
                    self.set_machines(&r["machines"]);
                }
            }
            Job::Doc(on) => {
                let Some(f) = self.doc_feeds.get_mut(&on) else {
                    return;
                };
                let took = f.waiting(now);
                if !f.answered(id, now, result.as_ref().err().cloned()) {
                    return;
                }
                if let (Some(m), Some(t)) = (&on, took) {
                    self.latency.insert(m.clone(), t);
                }
                if let Ok(r) = result {
                    let version = r["version"].as_u64().unwrap_or(0);
                    // A read sent before our own write may answer after it.
                    if self.docs.get(&on).is_none_or(|(v, _)| *v <= version) {
                        self.docs.insert(on, (version, r["value"].clone()));
                    }
                }
            }
            Job::Attach(address) => return self.attached(id, &address, result),
            Job::DocSet(on, value) => {
                if self.cleaning.get(&on).is_some_and(|(want, _)| *want == id) {
                    self.cleaning.remove(&on);
                }
                match result {
                    Ok(r) => {
                        let version = r["version"].as_u64().unwrap_or(0);
                        if self.docs.get(&on).is_none_or(|(v, _)| *v < version) {
                            self.docs.insert(on, (version, value));
                        }
                    }
                    Err(_) => {
                        // Changed meanwhile (or failing): read it again, try later.
                        self.clean_failed.insert(on.clone(), now);
                        self.want_doc(on, Duration::ZERO);
                    }
                }
            }
        }
        self.model_changed();
    }

    /// Tabs still holding an ephemeral session that has ended lose it (and are
    /// closed when nothing else is left in them), as the person would do by
    /// hand. Only where the list is complete: a machine that did not answer
    /// keeps its terminals as they were. Written in the background.
    fn clean_ended_ephemeral(&mut self) {
        if self.no_attach || self.list_feed.fresh.is_none() || self.ephemeral_known.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut ended: HashMap<Option<String>, Vec<(String, String, String)>> = HashMap::new();
        for s in &self.spaces {
            let answered = s.on.as_ref().is_none_or(|m| {
                !self.cut.contains_key(m)
                    && self
                        .machines
                        .iter()
                        .any(|(n, st)| n == m && st == "connected")
            });
            if !answered {
                continue;
            }
            for t in &s.tabs {
                for a in &t.terminals {
                    if self.ephemeral_known.contains(a) && self.term(a).is_none_or(|x| !x.live) {
                        let id = unqualify(&s.on, a).to_string();
                        ended.entry(s.on.clone()).or_default().push((
                            s.id.clone(),
                            t.id.clone(),
                            id,
                        ));
                    }
                }
            }
        }
        for (on, items) in ended {
            let recently_failed = self
                .clean_failed
                .get(&on)
                .is_some_and(|at| now.duration_since(*at) < Duration::from_secs(30));
            if self.cleaning.contains_key(&on) || recently_failed {
                continue;
            }
            let Some((version, mut value)) = self.docs.get(&on).cloned() else {
                continue;
            };
            let mut changed = false;
            for (space, tab, id) in &items {
                changed |= unplace_in(&mut value, space, tab, id);
            }
            if changed {
                let id = self.conn.call_async(
                    "doc.set",
                    json!({"name": layout::DOC, "on": on, "value": value, "version": version}),
                );
                self.jobs.insert(id, Job::DocSet(on.clone(), value));
                self.cleaning.insert(on, (id, now));
            }
        }
        // Forget the ones that are gone and placed nowhere.
        let placed: HashSet<&String> = self
            .spaces
            .iter()
            .flat_map(|s| s.tabs.iter().flat_map(|t| t.terminals.iter()))
            .collect();
        let terms = &self.terms;
        self.ephemeral_known
            .retain(|a| placed.contains(a) || terms.iter().any(|t| &t.address == a));
    }

    /// Machines from a list or `machine.list`; connected ones get their layout read.
    fn set_machines(&mut self, machines: &Value) {
        let was: Vec<String> = self.connected().map(str::to_string).collect();
        self.machines = machines
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|m| {
                        (
                            m["name"].as_str().unwrap_or("").to_string(),
                            m["state"].as_str().unwrap_or("").to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let connected: Vec<String> = self.connected().map(str::to_string).collect();
        let shown: Vec<String> = self.shown_machines().map(str::to_string).collect();
        // Only connected machines are asked. One reconnecting keeps showing
        // what it had (a jittery link flaps between the two, and its tabs
        // should not come and go); others show no layout.
        self.doc_feeds
            .retain(|on, _| on.as_ref().is_none_or(|m| connected.contains(m)));
        self.docs
            .retain(|on, _| on.as_ref().is_none_or(|m| shown.contains(m)));
        self.cut.retain(|m, _| connected.contains(m));
        let drop_clean: Vec<(Option<String>, u64)> = self
            .cleaning
            .iter()
            .filter(|(on, _)| !on.as_ref().is_none_or(|m| connected.contains(m)))
            .map(|(on, (id, _))| (on.clone(), *id))
            .collect();
        for (on, id) in drop_clean {
            self.cleaning.remove(&on);
            self.jobs.remove(&id);
            self.conn.cancel_async(id);
        }
        for m in connected {
            if !self.doc_feeds.contains_key(&Some(m.clone())) {
                self.want_doc(Some(m.clone()), Duration::ZERO);
            }
            if !was.contains(&m) {
                // Back: panes whose streams ended or got stuck attaching while
                // it was away attach again.
                let prefix = format!("{m}/");
                let stale_panes: Vec<String> = self
                    .panes
                    .iter()
                    .filter(|(a, p)| {
                        a.starts_with(&prefix) && (p.ended.is_some() || p.attaching.is_some())
                    })
                    .map(|(a, _)| a.clone())
                    .collect();
                for a in stale_panes {
                    if let Some(p) = self.panes.remove(&a)
                        && let Some((id, _, _)) = p.attaching
                    {
                        self.jobs.remove(&id);
                        self.conn.cancel_async(id);
                    }
                }
            }
        }
    }

    fn connected(&self) -> impl Iterator<Item = &str> {
        self.machines
            .iter()
            .filter(|(_, s)| s == "connected")
            .map(|(n, _)| n.as_str())
    }

    /// Machines whose last known layout and terminals are shown: connected
    /// ones, and ones reconnecting (`connecting`).
    fn shown_machines(&self) -> impl Iterator<Item = &str> {
        self.machines
            .iter()
            .filter(|(_, s)| s == "connected" || s == "connecting")
            .map(|(n, _)| n.as_str())
    }

    fn apply_list(&mut self, list: &Value, sent: Instant, now: Instant) {
        let fresh: Vec<Term> = list["terminals"]
            .as_array()
            .map(|a| a.iter().map(Term::from_json).collect())
            .unwrap_or_default();
        self.set_machines(&list["machines"]);
        let connected: Vec<String> = self.connected().map(str::to_string).collect();
        let connecting: Vec<String> = self
            .shown_machines()
            .filter(|m| !connected.iter().any(|c| c == m))
            .map(str::to_string)
            .collect();
        let took = now.duration_since(sent);
        let (mut terms, cut) = feed::merge_list(&self.terms, fresh, &connected, &connecting, took);
        feed::keep_spawned(&mut terms, &self.terms, &self.spawned, sent);
        feed::keep_patched(&mut terms, &self.terms, &self.patched, sent);
        self.spawned.retain(|_, at| *at > sent);
        self.patched.retain(|_, p| p.any_after(sent));
        for m in &connected {
            if cut.contains(m) {
                let since = self.seen.get(m).copied().unwrap_or(sent);
                self.cut.entry(m.clone()).or_insert(since);
                self.latency.insert(m.clone(), took);
            } else {
                self.cut.remove(m);
                self.seen.insert(m.clone(), now);
                if took < feed::SLOW {
                    // Its answer was in this quick list.
                    self.latency.insert(m.clone(), took);
                }
            }
        }
        self.terms = terms;
    }

    /// Spaces from each machine's layout, in sidebar order.
    fn rebuild_spaces(&mut self) {
        let mut machines: Vec<Option<String>> = vec![None];
        machines.extend(self.shown_machines().map(|m| Some(m.to_string())));
        let mut spaces = Vec::new();
        self.doc_errors.clear();
        for on in machines {
            let Some((_, value)) = self.docs.get(&on) else {
                // Not read yet, or it failed with nothing read before.
                if let Some(e) = self.doc_feeds.get(&on).and_then(|f| f.error.clone()) {
                    self.doc_errors
                        .push(format!("{}: doc.get: {e}", self.machine_name(&on)));
                }
                continue;
            };
            for s in value["spaces"].as_array().into_iter().flatten() {
                spaces.push(Space {
                    on: on.clone(),
                    id: s["id"].as_str().unwrap_or("").to_string(),
                    name: s["name"].as_str().unwrap_or("").to_string(),
                    folder: s["folder"].as_str().unwrap_or("").to_string(),
                    tabs: s["tabs"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|t| {
                            let mut ids = Vec::new();
                            layout::terminals(&t["root"], &mut ids);
                            Tab {
                                id: t["id"].as_str().unwrap_or("").to_string(),
                                name: t["name"].as_str().unwrap_or("").to_string(),
                                root: t["root"].clone(),
                                terminals: ids.iter().map(|i| qualify(&on, i)).collect(),
                            }
                        })
                        .collect(),
                });
            }
        }
        self.spaces = spaces;
    }

    /// After new terminals or layouts: the sidebar, the current tab, its panes.
    fn model_changed(&mut self) {
        self.rebuild_spaces();
        let unplaced: Vec<usize> = (0..self.terms.len())
            .filter(|&i| {
                let t = &self.terms[i];
                t.live
                    && self.docs.contains_key(&t.on)
                    && !self
                        .spaces
                        .iter()
                        .any(|s| s.tabs.iter().any(|tab| tab.terminals.contains(&t.address)))
            })
            .collect();
        (self.ephemeral, self.loose) = unplaced.into_iter().partition(|&i| self.terms[i].ephemeral);
        for t in self.terms.iter().filter(|t| t.ephemeral) {
            self.ephemeral_known.insert(t.address.clone());
        }
        if let Some(p) = self.peek.clone()
            && self.term(&p).is_none_or(|t| !t.live)
        {
            self.say(format!("ephemeral session {p} ended"));
            self.leave_peek();
        }
        self.clean_ended_ephemeral();
        self.track_attention();
        self.rebuild_rows();
        if self.current.as_ref().is_none_or(|c| self.tab(c).is_none()) {
            self.current = self.spaces.iter().find_map(|s| {
                s.tabs.first().map(|t| TabRef {
                    on: s.on.clone(),
                    space: s.id.clone(),
                    tab: t.id.clone(),
                })
            });
        }
        self.relayout();
        self.try_goto();
    }

    /// `--attach <t>`: goes there once the model has come in.
    pub fn goto_when_known(&mut self, which: String) {
        self.pending_goto = Some(which);
        self.try_goto();
    }

    /// `--attach` once its terminal and its machine's layout are known.
    fn try_goto(&mut self) {
        let Some(which) = self.pending_goto.clone() else {
            return;
        };
        let found = self
            .terms
            .iter()
            .find(|t| t.address == which || t.name.as_deref() == Some(which.as_str()))
            .map(|t| (t.address.clone(), t.on.clone()));
        match found {
            Some((address, on)) if self.docs.contains_key(&on) => {
                self.pending_goto = None;
                self.reveal(&address);
            }
            Some(_) => {}
            None if self.list_feed.fresh.is_some()
                && self.doc_feeds.values().all(Feed::settled) =>
            {
                self.pending_goto = None;
                self.say(format!("no terminal {which}"));
            }
            None => {}
        }
    }

    /// Facts an event carries, applied at once (the list that follows can be
    /// seconds away when a machine is slow).
    fn patch(&mut self, ev: &hc::Event) {
        let Some(address) = &ev.terminal else { return };
        let Some(t) = self.terms.iter_mut().find(|t| &t.address == address) else {
            return;
        };
        match ev.kind.as_str() {
            "status" if ev.data.get("status").is_some() => {
                let s = &ev.data["status"];
                t.status = s["state"].as_str().unwrap_or("").to_string();
                t.app = s["app"].as_str().unwrap_or("").to_string();
                self.patched.entry(address.clone()).or_default().status = Some(Instant::now());
            }
            "title" => match ev.data["title"].as_str() {
                Some(title) => {
                    t.title = title.to_string();
                    self.patched.entry(address.clone()).or_default().title = Some(Instant::now());
                }
                None => return,
            },
            _ => return,
        }
        self.track_attention();
    }

    /// What an event means for the model.
    fn event(&mut self, ev: hc::Event) {
        let machine = ev
            .terminal
            .as_deref()
            .and_then(|a| a.split_once('/'))
            .map(|(m, _)| m.to_string());
        match ev.kind.as_str() {
            // Facts of one terminal: the list has them.
            "status" | "title" | "turn" | "labels" | "keep" => {
                self.patch(&ev);
                self.want_list();
            }
            // hc-tui shows no sizes.
            "size" => {}
            // Terminals coming and going: other apps may have placed them.
            "created" | "removed" | "finished" | "lost" | "restarted" => {
                self.want_list();
                if self.doc_feeds.contains_key(&machine) {
                    self.want_doc(machine, feed::DEBOUNCE);
                }
            }
            "doc" => self.want_docs(),
            // heartbeat (every 15 s; also catches machines connecting or
            // dropping, and layouts changed elsewhere), missed, the snapshot,
            // and anything newer than this build.
            _ => {
                self.want_list();
                self.want_docs();
            }
        }
    }

    /// How `name`'s answers are coming (this machine: always fine).
    pub fn health(&self, name: &str) -> Health {
        let connected = self
            .machines
            .iter()
            .any(|(m, s)| m == name && s == "connected");
        if name == self.local || !connected {
            return Health::Ok;
        }
        let now = Instant::now();
        let on = Some(name.to_string());
        let mut stale_since = self.cut.get(name).copied();
        if let Some(f) = self.doc_feeds.get(&on)
            && self.docs.contains_key(&on)
            && (f.error.is_some() || f.waiting(now).is_some_and(|w| w >= feed::STALE_WAIT))
        {
            let t = f.fresh.unwrap_or(now);
            stale_since = Some(stale_since.map_or(t, |s| s.min(t)));
        }
        if let Some(t) = stale_since {
            return Health::Stale(now.duration_since(t));
        }
        // A call out longer than the last answer took says more than that answer.
        let out = self
            .doc_feeds
            .get(&on)
            .and_then(|f| f.waiting(now))
            .into_iter()
            .chain(
                self.panes
                    .iter()
                    .filter(|(a, _)| a.split_once('/').is_some_and(|(m, _)| m == name))
                    .filter_map(|(_, p)| p.attaching_for()),
            )
            .max();
        let last = self.latency.get(name).copied();
        match last.into_iter().chain(out).max() {
            Some(t) if t >= feed::SLOW => Health::Slow(t),
            _ => Health::Ok,
        }
    }

    fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        let mut machines: Vec<Option<String>> = vec![None];
        machines.extend(self.machines.iter().map(|(n, _)| Some(n.clone())));
        for on in machines {
            let state = match &on {
                None => "local".to_string(),
                Some(n) => self
                    .machines
                    .iter()
                    .find(|(m, _)| m == n)
                    .map(|(_, s)| s.clone())
                    .unwrap_or_default(),
            };
            if !rows.is_empty() {
                rows.push(Row::Gap);
            }
            rows.push(Row::Rule);
            rows.push(Row::Machine(self.machine_name(&on), state));
            for (si, s) in self.spaces.iter().enumerate().filter(|(_, s)| s.on == on) {
                if !matches!(rows.last(), Some(Row::Machine(..))) {
                    rows.push(Row::Gap);
                }
                rows.push(Row::Space(si));
                for (ti, t) in s.tabs.iter().enumerate() {
                    rows.push(Row::Tab(si, ti));
                    if t.terminals.len() > 1 {
                        rows.extend((0..t.terminals.len()).map(|pi| Row::Pane(si, ti, pi)));
                    }
                }
            }
            // Its ephemeral sessions: under the machine they run on, in no tab.
            let eph: Vec<usize> = self
                .ephemeral
                .iter()
                .copied()
                .filter(|&i| self.terms[i].on == on)
                .collect();
            if !eph.is_empty() {
                rows.push(Row::Gap);
                rows.push(Row::EphemeralHeader);
                rows.extend(eph.into_iter().map(Row::Loose));
            }
        }
        if !self.loose.is_empty() {
            rows.push(Row::Gap);
            rows.push(Row::LooseHeader);
            rows.extend(self.loose.iter().map(|&i| Row::Loose(i)));
        }
        self.rows = rows;
        if self.rows.is_empty() {
            self.nav_cursor = 0;
        } else {
            self.nav_cursor = self.nav_cursor.min(self.rows.len() - 1);
        }
    }

    pub fn tab(&self, r: &TabRef) -> Option<(&Space, &Tab)> {
        let s = self
            .spaces
            .iter()
            .find(|s| s.on == r.on && s.id == r.space)?;
        let t = s.tabs.iter().find(|t| t.id == r.tab)?;
        Some((s, t))
    }

    pub fn current_tab(&self) -> Option<(&Space, &Tab)> {
        self.current.as_ref().and_then(|c| self.tab(c))
    }

    fn tab_key(r: &TabRef) -> String {
        format!("{}:{}", r.on.as_deref().unwrap_or(""), r.tab)
    }

    pub fn focused(&self) -> Option<String> {
        if let Some(p) = &self.peek {
            return self.placed.iter().any(|(a, _)| a == p).then(|| p.clone());
        }
        let c = self.current.as_ref()?;
        let f = self.focus.get(&Self::tab_key(c))?;
        self.placed.iter().any(|(a, _)| a == f).then(|| f.clone())
    }

    fn set_focus(&mut self, address: &str) {
        if self.peek.is_some() {
            // Shown alone: nothing else to focus.
        } else if let Some(c) = &self.current {
            self.focus.insert(Self::tab_key(c), address.to_string());
        }
        self.attention.remove(address);
        self.predict.clear();
    }

    // ----- panes ----------------------------------------------------------

    pub fn set_area(&mut self, area: Rect) {
        if area != self.tab_area {
            self.tab_area = area;
            self.relayout();
        }
    }

    /// Lays out the current tab, attaching what it shows and letting go of the rest.
    pub fn relayout(&mut self) {
        let peek = self.peek.clone();
        let (placed, dividers) = match self.current_tab() {
            // An ephemeral session on its own, over the whole tab area.
            _ if peek.is_some() => (vec![(peek.unwrap_or_default(), self.tab_area)], Vec::new()),
            Some((space, tab)) => {
                let zoomed_local = self
                    .zoomed
                    .as_deref()
                    .map(|z| unqualify(&space.on, z).to_string());
                let p = layout::place(&tab.root, self.tab_area, zoomed_local.as_deref());
                let on = space.on.clone();
                (
                    p.panes
                        .into_iter()
                        .map(|(id, r)| (qualify(&on, &id), r))
                        .collect::<Vec<_>>(),
                    p.dividers,
                )
            }
            None => (Vec::new(), Vec::new()),
        };
        self.placed = placed;
        self.dividers = dividers;
        let wanted: Vec<String> = self.placed.iter().map(|(a, _)| a.clone()).collect();
        let gone: Vec<String> = self
            .panes
            .keys()
            .filter(|a| !wanted.contains(a))
            .cloned()
            .collect();
        for a in gone {
            // One still attaching is closed when its answer comes (`attached`).
            if let Some(p) = self.panes.remove(&a)
                && let Some(ch) = p.live_channel()
            {
                self.conn.send(ch, hc::CLOSE, &[]);
            }
        }
        for (address, rect) in self.placed.clone() {
            let size = (rect.width.max(1), rect.height.max(1));
            match self.panes.get_mut(&address) {
                Some(p) => {
                    if p.size != size {
                        p.size = size;
                        p.parser.set_size(nz(size.1), nz(size.0));
                        if let Some(ch) = p.live_channel() {
                            self.conn.send(ch, hc::RESIZE, &resize_payload(size));
                        }
                    }
                }
                None if self.no_attach => {}
                None => self.attach(&address, size),
            }
        }
        if self.focused().is_none()
            && let Some((a, _)) = self.placed.first().cloned()
        {
            self.set_focus(&a);
        }
        if let Some(f) = self.focused() {
            self.attention.remove(&f);
            self.claim_focus(&f, false);
        }
    }

    /// Tells the core this window is the one using `address`; the core then gives
    /// the terminal this window's size. Said when the focus changes, and again when
    /// you type after a pause. Not on every refresh: two windows showing one
    /// terminal at different sizes would keep taking it from each other, and its
    /// program would redraw each time.
    fn claim_focus(&mut self, address: &str, typing: bool) {
        // Still attaching: said when the attach is answered.
        let Some(ch) = self.panes.get(address).and_then(Pane::live_channel) else {
            return;
        };
        let now = Instant::now();
        let again = match self.focus_claim {
            Some((channel, at)) if channel == ch => typing && now.duration_since(at) > FOCUS_AGAIN,
            _ => true,
        };
        if again {
            self.conn.send(ch, hc::FOCUS, &[1]);
            self.focus_claim = Some((ch, now));
        }
    }

    /// Starts attaching a pane; its stream starts in `attached`, so a slow
    /// machine's pane never holds up the others (or your typing).
    fn attach(&mut self, address: &str, (cols, rows): (u16, u16)) {
        let mut pane = Pane::new(
            vt100::Parser::new_with_callbacks(nz(rows), nz(cols), SCROLLBACK, Clip::default()),
            (cols, rows),
        );
        let params = json!({"terminal": address, "cols": cols, "rows": rows, "history": HISTORY});
        let id = self.conn.call_async("terminal.attach", params);
        self.jobs.insert(id, Job::Attach(address.to_string()));
        pane.attaching = Some((id, (cols, rows), Instant::now()));
        self.panes.insert(address.to_string(), pane);
    }

    /// The answer to `attach`. It arrives before any bytes on its channel.
    fn attached(&mut self, id: u64, address: &str, result: Result<Value, String>) {
        let channel = result
            .as_ref()
            .ok()
            .and_then(|r| r["channel"].as_u64())
            .map(|c| c as u32)
            .filter(|&c| c != 0);
        let Some(p) = self
            .panes
            .get_mut(address)
            .filter(|p| p.attaching.is_some_and(|(want, _, _)| want == id))
        else {
            // The pane went away (another tab) while it was attaching.
            if let Some(c) = channel {
                self.conn.send(c, hc::CLOSE, &[]);
            }
            return;
        };
        let (_, asked, at) = p.attaching.take().expect("checked above");
        if let Some((m, _)) = address.split_once('/') {
            self.latency.insert(m.to_string(), at.elapsed());
        }
        match (result, channel) {
            (Ok(_), Some(c)) => {
                p.channel = Some(c);
                // The history replay starts now, however long the attach took.
                p.live_from = Instant::now() + Duration::from_millis(ATTACH_QUIET_MS);
                if p.size != asked {
                    self.conn.send(c, hc::RESIZE, &resize_payload(p.size));
                }
                let typed = std::mem::take(&mut p.queued);
                if !typed.is_empty() {
                    self.conn.send(c, hc::DATA, &typed);
                }
                if self.focused().as_deref() == Some(address) {
                    self.claim_focus(address, false);
                }
            }
            (Err(e), _) => p.ended = Some(format!("terminal.attach: {e}")),
            (Ok(_), None) => p.ended = Some("terminal.attach: no channel".into()),
        }
    }

    pub fn incoming(&mut self, msg: Incoming) {
        match msg {
            Incoming::Stream { channel, data } => {
                let focused = self.focused();
                let mut copied = None;
                if let Some((address, p)) = self
                    .panes
                    .iter_mut()
                    .find(|(_, p)| p.live_channel() == Some(channel))
                {
                    self.conn
                        .send(channel, hc::CREDIT, &(data.len() as u32).to_le_bytes());
                    p.feed(&data, self.settings.sync_redraws);
                    if focused.as_deref() == Some(address.as_str()) {
                        self.predict.reconcile(p.parser.screen());
                    }
                    if let Some(bytes) = p.parser.callbacks_mut().pending.take()
                        && Instant::now() >= p.live_from
                    {
                        copied = Some((address.clone(), bytes));
                    }
                }
                if let Some((address, bytes)) = copied {
                    self.forward_clipboard(&address, &bytes);
                }
            }
            Incoming::Closed { channel, reason } => {
                if let Some(p) = self
                    .panes
                    .values_mut()
                    .find(|p| p.live_channel() == Some(channel))
                {
                    p.ended = Some(
                        reason
                            .as_ref()
                            .and_then(|r| r["reason"].as_str().map(str::to_string))
                            .unwrap_or_else(|| "ended".into()),
                    );
                }
                self.want_list();
            }
            Incoming::Reply { id, result } => self.reply(id, result),
            Incoming::Changed => self.want_list(),
            Incoming::Event(ev) => self.event(ev),
            Incoming::Lost(why) => self.say(format!("{why}; restart hc-tui once the core is back")),
        }
    }

    pub fn shutdown(&mut self) {
        for (_, p) in self.panes.drain() {
            if let Some(ch) = p.live_channel() {
                self.conn.send(ch, hc::CLOSE, &[]);
            }
        }
    }

    /// Bytes for a pane's program; kept until it is attached when it is not yet.
    fn send_to_pane(&mut self, address: &str, bytes: &[u8]) {
        let Some(p) = self.panes.get_mut(address).filter(|p| p.ended.is_none()) else {
            return;
        };
        if let Some(ch) = p.channel {
            self.conn.send(ch, hc::DATA, bytes);
        } else if p.queued.len() + bytes.len() <= QUEUED_MAX {
            p.queued.extend_from_slice(bytes);
        }
    }

    // ----- input ----------------------------------------------------------

    pub fn input(&mut self, incoming: &[u8]) {
        let mut owned = std::mem::take(&mut self.pending);
        // hc-tui's own menus know enter only as enter.
        match keys::plain_enter(incoming) {
            Some(plain) if self.mode != Mode::Normal => owned.extend_from_slice(plain),
            _ => owned.extend_from_slice(incoming),
        }
        let mut bytes = &owned[..];
        while !bytes.is_empty() {
            match keys::parse_mouse(bytes) {
                keys::MouseParse::Done(m, used) => {
                    bytes = &bytes[used..];
                    self.mouse_event(m);
                    continue;
                }
                keys::MouseParse::Partial => {
                    self.pending = bytes.to_vec();
                    return;
                }
                keys::MouseParse::NotMouse => {}
            }
            if self.mode == Mode::Normal {
                // Up to the prefix or the next mouse report goes to the program.
                let stop = bytes
                    .iter()
                    .enumerate()
                    .skip(1)
                    .position(|(i, &b)| b == 0x1b && bytes.get(i + 1) == Some(&b'['))
                    .map(|p| p + 1);
                let prefix = bytes.iter().position(|&b| b == 0x02);
                match (prefix, stop) {
                    (Some(at), s) if s.is_none_or(|s| at < s) => {
                        self.forward(&bytes[..at]);
                        self.mode = Mode::Prefix;
                        bytes = &bytes[at + 1..];
                    }
                    (_, Some(s)) => {
                        self.forward(&bytes[..s]);
                        bytes = &bytes[s..];
                    }
                    _ => {
                        self.forward(bytes);
                        return;
                    }
                }
                continue;
            }
            let (key, used) = keys::parse_key(bytes);
            bytes = &bytes[used.max(1)..];
            self.key(key);
        }
    }

    fn forward(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let Some(f) = self.focused() else { return };
        self.claim_focus(&f, true);
        // ctrl+enter / shift+enter: as `CSI u` for a program that asked for such
        // keys (or a coding agent, which reads them), else what terminals
        // always sent: a line feed / a plain enter.
        if let Some(plain) = keys::plain_enter(bytes) {
            let csi_u = self
                .panes
                .get(&f)
                .is_some_and(|p| p.parser.callbacks().wants_csi_u())
                || self.term(&f).is_some_and(|t| !t.app.is_empty());
            if csi_u {
                self.selection = None;
                return self.send_raw(&f, bytes);
            }
            return self.forward(plain);
        }
        // alt+v / ctrl+v: Claude Code's image paste. Claude on another machine reads
        // that machine's clipboard, so bring the image from this one.
        if (bytes == b"\x1bv" || bytes == b"\x16")
            && self.settings.paste_images
            && self
                .term(&f)
                .is_some_and(|t| t.on.is_some() && !t.app.is_empty())
        {
            self.image_pending = Some((f, Some(bytes.to_vec())));
            return;
        }
        if let Some(p) = self.panes.get_mut(&f)
            && p.ended.is_none()
        {
            self.selection = None;
            // Typing brings a scrolled-back pane to the bottom again.
            p.parser.screen_mut().set_scrollback(0);
            if p.channel.is_some() {
                // Nothing to predict on before its screen has come.
                self.predict.typed(bytes, p.parser.screen());
            }
            self.last_typed = Some(Instant::now());
            self.send_to_pane(&f, bytes);
        }
    }

    // ----- copy -----------------------------------------------------------

    /// Opens the copy picker for the focused Claude pane, or (`newest`) copies
    /// the newest code block straight away.
    /// Asks for the copy picker; it is filled after the next frame, so
    /// "reading…" shows while a remote transcript comes over.
    pub fn open_copy(&mut self, newest: bool) {
        self.copy_pending = Some(newest);
        self.say("reading Claude's transcript…");
    }

    pub fn has_pending(&self) -> bool {
        self.copy_pending.is_some() || self.image_pending.is_some()
    }

    /// Work asked for during input that should wait until it has been drawn.
    pub fn run_pending(&mut self) {
        if let Some((address, key)) = self.image_pending.take() {
            self.paste_image(&address, key);
        }
        if let Some(newest) = self.copy_pending.take() {
            self.message = None;
            self.load_copy(newest);
        }
    }

    /// Sends bytes to a pane's program as they are (no echo prediction).
    fn send_raw(&mut self, address: &str, bytes: &[u8]) {
        self.send_to_pane(address, bytes);
    }

    /// Pastes the clipboard image into the focused pane now (`--snapshot paste=`).
    pub fn paste_focused_image(&mut self) {
        if let Some(f) = self.focused() {
            self.paste_image(&f, None);
        }
    }

    /// Puts the image on this computer's clipboard into a file beside the pane's
    /// terminal and pastes its path, which Claude Code attaches as an image. Without an image, `key` (the alt+v / ctrl+v that asked) goes on
    /// to the program unchanged.
    fn paste_image(&mut self, address: &str, key: Option<Vec<u8>>) {
        self.message = None;
        let image = match crate::paste::clipboard_image() {
            Ok(Some(image)) => image,
            found => {
                match key {
                    Some(k) => self.send_raw(address, &k),
                    None => self.say(match found {
                        Err(e) => format!("reading the clipboard failed: {e}"),
                        _ => "no image on the clipboard".into(),
                    }),
                }
                return;
            }
        };
        let (bytes, ext) = image;
        if bytes.len() > crate::paste::IMAGE_MAX {
            return self.say(format!(
                "image too big ({} MB, at most 8)",
                bytes.len() >> 20
            ));
        }
        let r = self.conn.call(
            "terminal.put",
            json!({
                "terminal": address,
                "name": format!("paste.{ext}"),
                "data": crate::copy::b64encode(&bytes),
            }),
        );
        let path = match r {
            Ok(r) => r["path"].as_str().unwrap_or("").to_string(),
            Err(e) => return self.say(format!("sending the image failed: {e:#}")),
        };
        if path.is_empty() {
            return self.say("sending the image failed: the core gave no path");
        }
        let bracketed = self
            .panes
            .get(address)
            .is_some_and(|p| p.parser.screen().bracketed_paste());
        let text = if bracketed {
            format!("\x1b[200~{path}\x1b[201~")
        } else {
            path.clone()
        };
        self.send_raw(address, text.as_bytes());
        self.say(format!(
            "pasted image ({} KB) via {path}",
            bytes.len().div_ceil(1024)
        ));
    }

    fn load_copy(&mut self, newest: bool) {
        let items = match self.copy_items() {
            Ok(items) if !items.is_empty() => items,
            Ok(_) => return self.say("nothing to copy yet: Claude hasn't replied in this session"),
            Err(e) => return self.say(e),
        };
        if newest {
            self.copy_out(&items[0]);
        } else {
            self.mode = Mode::Copy { items, cursor: 0 };
        }
    }

    /// Code blocks of the last replies (newest first), then the whole last reply.
    fn copy_items(&mut self) -> Result<Vec<CopyItem>, String> {
        let focused = self.focused().ok_or("no pane is focused")?;
        let term = self.term(&focused).cloned().ok_or("no terminal here")?;
        if term.app != "claude-code" {
            return Err(
                "ctrl+b y copies from Claude panes; elsewhere drag with the mouse to select".into(),
            );
        }
        let tail = self.transcript_tail(&term)?;
        let replies = crate::copy::replies(&tail);
        let mut items = Vec::new();
        for reply in replies.iter().rev().take(6) {
            for b in crate::copy::code_blocks(reply).into_iter().rev() {
                let first = b.text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                let n = b.text.lines().count();
                let lang = if b.lang.is_empty() { "text" } else { &b.lang };
                items.push(CopyItem {
                    label: format!(
                        "[{lang}] {} · {n} line{}",
                        first.trim(),
                        if n == 1 { "" } else { "s" }
                    ),
                    text: b.text,
                });
            }
        }
        items.truncate(20);
        if let Some(last) = replies.last() {
            items.push(CopyItem {
                label: format!("whole last reply · {} lines", last.lines().count()),
                text: last.clone(),
            });
        }
        Ok(items)
    }

    /// The transcript (its end, for other machines) of `term`'s Claude session, on whatever
    /// machine it runs. With several sessions in one folder, the one whose
    /// title matches the terminal's wins, else the newest.
    fn transcript_tail(&mut self, term: &Term) -> Result<String, String> {
        // Remote: at most this many lines of Claude's text and your prompts.
        const LINES: usize = 600;
        let slug = crate::copy::slug(&term.cwd);
        let marker = serde_json::to_string(&term.title)
            .map(|t| format!("\"aiTitle\":{t}"))
            .unwrap_or_default();
        let matches = |text: &str| term.title.is_empty() || text.contains(&marker);
        let mut first: Option<String> = None;
        match &term.on {
            None => {
                let home = std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .ok_or("no home folder")?;
                let dir = std::path::Path::new(&home)
                    .join(".claude")
                    .join("projects")
                    .join(&slug);
                let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> =
                    std::fs::read_dir(&dir)
                        .map_err(|_| format!("no Claude sessions in {}", dir.display()))?
                        .flatten()
                        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
                        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                        .collect();
                files.sort_by_key(|f| std::cmp::Reverse(f.0));
                for (_, path) in files.iter().take(5) {
                    let Ok(text) = std::fs::read_to_string(path) else {
                        continue;
                    };
                    if matches(&text) {
                        return Ok(text);
                    }
                    first.get_or_insert(text);
                }
            }
            Some(machine) => {
                // One round trip: the machine picks the session and sends only
                // Claude's text and your prompts (no tool output, which is
                // most of a transcript's megabytes).
                let argv: Vec<String> = if crate::copy::is_windows_path(&term.cwd) {
                    let script = format!(
                        r#"[Console]::OutputEncoding = [Text.Encoding]::UTF8
$d = Join-Path $HOME ('.claude\projects\' + $env:HCT_SLUG)
$files = @(Get-ChildItem -LiteralPath $d -Filter *.jsonl -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 5)
if ($files.Count -eq 0) {{ exit 3 }}
$pick = $files[0]
if ($env:HCT_MARK) {{ foreach ($f in $files) {{ if (Select-String -LiteralPath $f.FullName -SimpleMatch -Pattern $env:HCT_MARK -Quiet) {{ $pick = $f; break }} }} }}
Select-String -LiteralPath $pick.FullName -SimpleMatch -Encoding UTF8 -Pattern '"type":"assistant"','"type":"user"' | Where-Object {{ $l = $_.Line; $l -notlike '*"tool_result"*' -and $l -notlike '*"type":"api-request*' -and ($l -like '*"type":"text"*' -or $l -like '*"type":"user"*') }} | Select-Object -Last {LINES} | ForEach-Object {{ $_.Line }}"#
                    );
                    [
                        "powershell",
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        &script,
                    ]
                    .map(String::from)
                    .to_vec()
                } else {
                    let script = format!(
                        r#"d="$HOME/.claude/projects/$HCT_SLUG"
files=$(ls -t "$d"/*.jsonl 2>/dev/null | head -5)
[ -n "$files" ] || exit 3
pick=$(printf '%s\n' "$files" | head -1)
if [ -n "$HCT_MARK" ]; then for f in $files; do if grep -qF -- "$HCT_MARK" "$f"; then pick=$f; break; fi; done; fi
grep -F -e '"type":"assistant"' -e '"type":"user"' "$pick" | grep -vF -e '"tool_result"' -e '"type":"api-request' | grep -F -e '"type":"text"' -e '"type":"user"' | tail -n {LINES}"#
                    );
                    ["sh", "-c", &script].map(String::from).to_vec()
                };
                let mark = if term.title.is_empty() { "" } else { &marker };
                let r = self
                    .conn
                    .call(
                        "machine.exec",
                        json!({
                            "argv": argv,
                            "on": machine,
                            "timeout": 30,
                            "env": {"HCT_SLUG": slug, "HCT_MARK": mark},
                        }),
                    )
                    .map_err(|e| format!("{e:#}"))?;
                if r["code"] == 3 {
                    return Err(format!("no Claude sessions for {} on {machine}", term.cwd));
                }
                let out = crate::copy::b64decode(r["stdout"].as_str().unwrap_or(""));
                let text = String::from_utf8_lossy(&out)
                    .trim_start_matches('\u{feff}')
                    .to_string();
                if text.trim().is_empty() {
                    let err = crate::copy::b64decode(r["stderr"].as_str().unwrap_or(""));
                    let err = String::from_utf8_lossy(&err);
                    let err = err.lines().next().unwrap_or("no output");
                    return Err(format!("reading the transcript on {machine} failed: {err}"));
                }
                return Ok(text);
            }
        }
        first.ok_or_else(|| format!("no Claude session found for {}", term.cwd))
    }

    fn copy_out(&mut self, item: &CopyItem) {
        match crate::copy::to_clipboard(&item.text) {
            Ok(()) => {
                let n = item.text.lines().count();
                self.say(format!("copied {n} line{}", if n == 1 { "" } else { "s" }));
            }
            Err(e) => self.say(format!("copy failed: {e}")),
        }
    }

    fn copy_key(&mut self, items: Vec<CopyItem>, cursor: usize, key: Key) {
        let n = items.len();
        let pick = match key {
            Key::Char('j') | Key::Down | Key::Tab => {
                self.mode = Mode::Copy {
                    items,
                    cursor: (cursor + 1) % n,
                };
                return;
            }
            Key::Char('k') | Key::Up | Key::BackTab => {
                self.mode = Mode::Copy {
                    items,
                    cursor: (cursor + n - 1) % n,
                };
                return;
            }
            Key::Enter | Key::Char('y') | Key::Char(' ') => Some(cursor),
            Key::Char(d @ '1'..='9') => Some(d as usize - '1' as usize).filter(|&i| i < n),
            _ => None,
        };
        self.mode = Mode::Normal;
        if let Some(i) = pick {
            self.copy_out(&items[i]);
        }
    }

    /// A click on a picker row copies it; outside closes the picker.
    fn copy_click(&mut self, m: keys::Mouse) {
        let Mode::Copy { items, .. } = self.mode.clone() else {
            return;
        };
        let r = self.copy_view.get();
        self.mode = Mode::Normal;
        if !contains(r, m.x, m.y) || m.y == r.y {
            return;
        }
        if let Some(item) = items.get((m.y - r.y - 1) as usize) {
            self.copy_out(item);
        }
    }

    // ----- settings -------------------------------------------------------

    pub fn open_settings(&mut self) {
        self.mode = Mode::Settings { cursor: 0 };
    }

    /// (name, shown value) for each row of the settings popup.
    pub fn settings_rows(&self) -> Vec<(&'static str, String)> {
        let s = &self.settings;
        let onoff = |b: bool| if b { "on" } else { "off" }.to_string();
        vec![
            ("theme", crate::theme::by_name(&s.theme).name.to_string()),
            ("pane gap", s.pane_gap.to_string()),
            ("mouse", onoff(self.mouse)),
            ("predictive echo", onoff(self.predict.enabled)),
            ("sidebar width", s.sidebar_width.to_string()),
            ("copy from apps", onoff(s.forward_clipboard)),
            ("sync redraws", onoff(s.sync_redraws)),
            ("cursor", s.cursor.clone()),
            ("paste images", onoff(s.paste_images)),
            ("paint edges", onoff(s.paint_edges)),
        ]
    }

    /// Moves the value of settings row `row` one step (`delta` -1 or +1).
    fn change_setting(&mut self, row: usize, delta: isize) {
        match row {
            0 => self.settings.theme = crate::theme::step(&self.settings.theme, delta).name.into(),
            1 => {
                let gaps = settings::GAPS;
                let i = gaps
                    .iter()
                    .position(|&g| g == self.settings.pane_gap)
                    .unwrap_or(1) as isize;
                self.settings.pane_gap =
                    gaps[(i + delta).clamp(0, gaps.len() as isize - 1) as usize];
            }
            2 => {
                let on = !self.mouse;
                self.set_mouse(on);
                self.settings.mouse = on;
            }
            3 => {
                self.predict.enabled = !self.predict.enabled;
                self.predict.clear();
                self.settings.predict = self.predict.enabled;
            }
            4 => {
                let w = self.settings.sidebar_width as isize + delta * 2;
                self.settings.sidebar_width = w.clamp(
                    settings::SIDEBAR_MIN as isize,
                    settings::SIDEBAR_MAX as isize,
                ) as u16;
            }
            5 => self.settings.forward_clipboard = !self.settings.forward_clipboard,
            6 => {
                self.settings.sync_redraws = !self.settings.sync_redraws;
                if !self.settings.sync_redraws {
                    self.panes.values_mut().for_each(Pane::release);
                }
            }
            7 => {
                let n = settings::CURSORS.len() as isize;
                let i = settings::CURSORS
                    .iter()
                    .position(|&c| c == self.settings.cursor)
                    .unwrap_or(0) as isize;
                self.settings.cursor = settings::CURSORS[(i + delta).rem_euclid(n) as usize].into();
            }
            8 => self.settings.paste_images = !self.settings.paste_images,
            9 => self.settings.paint_edges = !self.settings.paint_edges,
            _ => return,
        }
        self.save_settings();
    }

    /// A program in a pane put text on the clipboard (OSC 52), e.g. Claude Code
    /// after you drag-select in it. That program may run on another machine, so
    /// pass the text on to the clipboard where you are.
    fn forward_clipboard(&mut self, address: &str, bytes: &[u8]) {
        if !self.settings.forward_clipboard || bytes.is_empty() || bytes.len() > CLIP_MAX {
            return;
        }
        let text = String::from_utf8_lossy(bytes).into_owned();
        let from = self
            .term(address)
            .map(|t| t.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| address.to_string());
        match crate::copy::to_clipboard(&text) {
            Ok(()) => self.say(format!(
                "copied {} characters from {from}",
                text.chars().count()
            )),
            Err(e) => self.say(format!("copy failed: {e}")),
        }
    }

    fn save_settings(&mut self) {
        if let Err(e) = self.settings.save() {
            self.say(format!("settings not saved: {e}"));
        }
    }

    fn settings_key(&mut self, cursor: usize, key: Key) {
        let n = self.settings_rows().len();
        let cursor = match key {
            Key::Char('j') | Key::Down | Key::Tab => (cursor + 1) % n,
            Key::Char('k') | Key::Up | Key::BackTab => (cursor + n - 1) % n,
            Key::Char('l') | Key::Right | Key::Enter | Key::Char(' ') => {
                self.change_setting(cursor, 1);
                cursor
            }
            Key::Char('h') | Key::Left => {
                self.change_setting(cursor, -1);
                cursor
            }
            Key::Esc | Key::Ctrl('[') | Key::Char('q') => {
                self.mode = Mode::Normal;
                return;
            }
            _ => cursor,
        };
        self.mode = Mode::Settings { cursor };
    }

    /// A click in the popup picks a row; on its value, the left half steps back.
    fn settings_click(&mut self, m: keys::Mouse) {
        let r = self.settings_view.get();
        if !contains(r, m.x, m.y) {
            self.mode = Mode::Normal;
            return;
        }
        // Border, then one line per row.
        let row = (m.y - r.y) as usize;
        if row == 0 || row > self.settings_rows().len() {
            return;
        }
        let row = row - 1;
        // Inside the border: " ▸ " (3) + name (17), then "‹ " and the value.
        let arrow = r.x + 1 + 20;
        if m.x >= arrow {
            let back = m.x <= arrow + 1;
            self.change_setting(row, if back { -1 } else { 1 });
        }
        self.mode = Mode::Settings { cursor: row };
    }

    // ----- mouse ----------------------------------------------------------

    pub fn set_mouse(&mut self, on: bool) {
        self.mouse = on;
        crate::term_io::set_mouse(on);
    }

    fn mouse_event(&mut self, m: keys::Mouse) {
        match self.mode {
            Mode::Help => {
                if m.left_press() {
                    self.mode = Mode::Normal;
                }
                return;
            }
            Mode::Copy { .. } => {
                if m.left_press() {
                    self.copy_click(m);
                }
                return;
            }
            Mode::Settings { .. } => {
                if m.left_press() {
                    self.settings_click(m);
                }
                return;
            }
            Mode::Picker { .. } | Mode::Prompt(..) | Mode::Confirm(_) => return,
            Mode::Prefix | Mode::Resize => {
                if !m.motion() && m.wheel().is_none() {
                    self.mode = Mode::Normal;
                }
            }
            Mode::Navigate | Mode::Normal => {}
        }
        if self.selection.as_ref().is_some_and(|s| s.dragging) {
            self.select_drag(m);
            return;
        }
        if m.left_press() {
            self.selection = None;
        }
        if let Some((d, _)) = self.drag.clone() {
            let along = if d.vertical { m.x } else { m.y };
            if m.release {
                self.drag = None;
                self.drop_divider(&d, along);
            } else if m.motion() {
                self.drag = Some((d, along));
            }
            return;
        }
        if m.left_press() && contains(self.copy_chip.get(), m.x, m.y) {
            self.open_copy(false);
            return;
        }
        let (side, _) = self.sidebar_view.get();
        if self.sidebar && contains(side, m.x, m.y) {
            let (_, offset) = self.sidebar_view.get();
            if m.left_press() {
                self.sidebar_click(offset + (m.y - side.y) as usize);
            } else if let Some(up) = m.wheel() {
                if self.mode == Mode::Navigate {
                    // The list follows the cursor here, so the wheel moves that.
                    let key = if up { Key::Up } else { Key::Down };
                    (0..3).for_each(|_| self.navigate_key(key));
                } else {
                    let last = self.rows.len().saturating_sub(side.height as usize);
                    let cur = self.sidebar_scroll.get().unwrap_or(offset).min(last);
                    let next = if up { cur.saturating_sub(3) } else { cur + 3 };
                    self.sidebar_scroll.set(Some(next.min(last)));
                }
            }
            return;
        }
        if !contains(self.tab_area, m.x, m.y) {
            return;
        }
        if m.left_press()
            && let Some(d) = self
                .dividers
                .iter()
                .find(|d| contains(d.rect, m.x, m.y))
                .cloned()
        {
            let along = if d.vertical { m.x } else { m.y };
            self.drag = Some((d, along));
            return;
        }
        let Some((address, rect)) = self
            .placed
            .iter()
            .find(|(_, r)| contains(*r, m.x, m.y))
            .cloned()
        else {
            return;
        };
        self.pane_mouse(&address, rect, m);
    }

    fn pane_mouse(&mut self, address: &str, rect: Rect, m: keys::Mouse) {
        let (col, row) = (m.x - rect.x, m.y - rect.y);
        let pressed = !m.release && !m.motion() && m.wheel().is_none();
        if pressed && self.focused().as_deref() != Some(address) {
            if self.mode == Mode::Navigate {
                self.mode = Mode::Normal;
            }
            self.set_focus(address);
            self.relayout();
        }
        // Agents (claude, codex...) read arrows as "pick another answer", so the
        // wheel never turns into arrow keys for them.
        let agent = self.term(address).is_some_and(|t| !t.app.is_empty());
        let Some(p) = self.panes.get_mut(address) else {
            return;
        };
        let Some(ch) = p.live_channel() else {
            return;
        };
        let screen = p.parser.screen();
        let (mode, encoding) = (
            screen.mouse_protocol_mode(),
            screen.mouse_protocol_encoding(),
        );
        // The program handles the mouse itself (editors, htop, Claude Code...),
        // except alt+drag, which always selects here.
        let own_select = m.left_press() && m.alt();
        if mode != vt100::MouseProtocolMode::None && !own_select {
            if let Some(bytes) = keys::encode_mouse(&m, col, row, mode, encoding) {
                self.conn.send(ch, hc::DATA, &bytes);
            }
            return;
        }
        if m.left_press() {
            // A drag from here selects text (shift+drag still uses the terminal's own).
            self.selection = Some(Selection {
                address: address.to_string(),
                rect,
                start: (row, col),
                end: (row, col),
                dragging: true,
            });
            return;
        }
        let Some(up) = m.wheel() else { return };
        if screen.alternate_screen() {
            if agent {
                return;
            }
            // Full-screen programs without mouse support (less, man): arrow keys.
            let key: &[u8] = match (up, screen.application_cursor()) {
                (true, false) => b"\x1b[A",
                (false, false) => b"\x1b[B",
                (true, true) => b"\x1bOA",
                (false, true) => b"\x1bOB",
            };
            self.conn.send(ch, hc::DATA, &key.repeat(3));
            return;
        }
        let now = screen.scrollback();
        let next = if up { now + 3 } else { now.saturating_sub(3) };
        p.parser.screen_mut().set_scrollback(next);
    }

    /// A drag that started in a pane: follow it (kept inside that pane) and,
    /// on release, copy what it covers. Lines the screen only wrapped are joined.
    fn select_drag(&mut self, m: keys::Mouse) {
        let Some(sel) = self.selection.as_mut() else {
            return;
        };
        let r = sel.rect;
        let col = m.x.clamp(r.x, r.x + r.width.saturating_sub(1)) - r.x;
        let row = m.y.clamp(r.y, r.y + r.height.saturating_sub(1)) - r.y;
        sel.end = (row, col);
        if !m.release {
            return;
        }
        sel.dragging = false;
        if sel.start == sel.end {
            self.selection = None;
            return;
        }
        let (a, b) = sel.ordered();
        let address = sel.address.clone();
        let Some(p) = self.panes.get(&address) else {
            return;
        };
        let text = p.parser.screen().contents_between(a.0, a.1, b.0, b.1 + 1);
        let text = text
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n");
        if text.trim().is_empty() {
            self.selection = None;
            return;
        }
        self.copy_out(&CopyItem {
            label: String::new(),
            text,
        });
    }

    fn sidebar_click(&mut self, row: usize) {
        if self.mode == Mode::Navigate {
            self.mode = Mode::Normal;
        }
        let tab_ref = |app: &App, si: usize, ti: usize| {
            let s = &app.spaces[si];
            TabRef {
                on: s.on.clone(),
                space: s.id.clone(),
                tab: s.tabs[ti].id.clone(),
            }
        };
        match self.rows.get(row).cloned() {
            Some(Row::Tab(si, ti)) => {
                let r = tab_ref(self, si, ti);
                self.activate(r);
            }
            Some(Row::Pane(si, ti, pi)) => {
                if let Some(a) = self.spaces[si].tabs[ti].terminals.get(pi).cloned() {
                    self.reveal(&a);
                }
            }
            Some(Row::Space(si)) if !self.spaces[si].tabs.is_empty() => {
                let r = tab_ref(self, si, 0);
                self.activate(r);
            }
            Some(Row::Loose(i)) => self.adopt(i),
            _ => {}
        }
    }

    /// Ends a divider drag: the line goes where the pointer is.
    fn drop_divider(&mut self, d: &layout::Divider, at: u16) {
        let Some(c) = self.current.clone() else {
            return;
        };
        let cells = at.saturating_sub(d.start);
        let here = if d.vertical { d.rect.x } else { d.rect.y };
        if at == here {
            return;
        }
        let (space, tab) = (c.space.clone(), c.tab.clone());
        let d = d.clone();
        self.edit_doc(&c.on, |doc| match layout::find_tab(doc, &space, &tab) {
            Some(t) => {
                if layout::set_split(&mut t["root"], &d, cells) {
                    Edit::Applied
                } else {
                    Edit::Noop
                }
            }
            None => Edit::Missing,
        });
    }

    fn key(&mut self, key: Key) {
        match self.mode.clone() {
            Mode::Normal => {}
            Mode::Prefix => {
                self.mode = Mode::Normal;
                match keys::prefix_action(key) {
                    Some(action) => self.action(action),
                    None => self.say("unbound key after prefix (ctrl+b ? for help)"),
                }
            }
            Mode::Navigate => self.navigate_key(key),
            Mode::Resize => self.resize_key(key),
            Mode::Picker { .. } => self.picker_key(key),
            Mode::Help => self.mode = Mode::Normal,
            Mode::Prompt(kind, text) => self.prompt_key(kind, text, key),
            Mode::Settings { cursor } => self.settings_key(cursor, key),
            Mode::Copy { items, cursor } => self.copy_key(items, cursor, key),
            Mode::Confirm(what) => {
                self.mode = Mode::Normal;
                if matches!(key, Key::Char('y' | 'Y') | Key::Enter) {
                    self.confirmed(what);
                }
            }
        }
    }

    fn action(&mut self, action: Action) {
        use Action::*;
        match action {
            NewTab => self.new_tab(),
            SplitVertical => self.split("row"),
            SplitHorizontal => self.split("column"),
            Focus(d) => {
                if let Some(a) = self.neighbor(d) {
                    self.set_focus(&a);
                    self.relayout();
                }
            }
            Swap(d) => self.swap(d),
            NavigateWorkspace => {
                self.sidebar = true;
                self.nav_cursor = self.current_row().unwrap_or(0);
                self.mode = Mode::Navigate;
            }
            Detach => self.quit = true,
            Zoom => {
                if self.peek.is_some() {
                    return;
                }
                self.zoomed = if self.zoomed.is_some() {
                    None
                } else {
                    self.focused()
                };
                self.relayout();
            }
            ClosePane => {
                if let Some(f) = self.focused() {
                    // Its program already ended (e.g. `exit`): nothing to lose, no question.
                    let ended = self.panes.get(&f).is_some_and(|p| p.ended.is_some())
                        || self.term(&f).is_some_and(|t| !t.live);
                    if ended {
                        self.confirmed(Confirm::ClosePane(f));
                    } else {
                        self.mode = Mode::Confirm(Confirm::ClosePane(f));
                    }
                }
            }
            ResizeMode => {
                if self.placed.len() > 1 {
                    self.mode = Mode::Resize;
                } else {
                    self.say("nothing to resize: the tab has one pane");
                }
            }
            CopyMode => self.say("copy mode is not in hc-tui yet"),
            NextTab => self.step_tab(1),
            PreviousTab => self.step_tab(-1),
            SwitchTab(n) => {
                if let Some(c) = self.current.clone()
                    && let Some(s) = self.spaces.iter().find(|s| s.on == c.on && s.id == c.space)
                    && let Some(t) = s.tabs.get(n)
                {
                    let r = TabRef {
                        on: c.on,
                        space: c.space,
                        tab: t.id.clone(),
                    };
                    self.activate(r);
                }
            }
            RenameTab => {
                if self.peek.is_some() {
                    return self.say("an ephemeral session is in no tab");
                }
                let name = self
                    .current_tab()
                    .map(|(_, t)| t.name.clone())
                    .unwrap_or_default();
                self.mode = Mode::Prompt(Prompt::RenameTab, name);
            }
            CloseTab => {
                if self.peek.is_some() {
                    return self.say("an ephemeral session is in no tab (ctrl+b x closes it)");
                }
                if let Some(c) = self.current.clone() {
                    self.mode = Mode::Confirm(Confirm::CloseTab(c));
                }
            }
            NewWorkspace => {
                // Starts on the machine you are looking at; tab picks another.
                let on = self
                    .focused()
                    .and_then(|f| self.term(&f).and_then(|t| t.on.clone()))
                    .or_else(|| self.current.as_ref().and_then(|c| c.on.clone()));
                self.mode = Mode::Prompt(Prompt::NewWorkspace(on), String::new());
            }
            RenameWorkspace => {
                if self.peek.is_some() {
                    return self.say("an ephemeral session is in no workspace");
                }
                let name = self
                    .current_tab()
                    .map(|(s, _)| s.name.clone())
                    .unwrap_or_default();
                self.mode = Mode::Prompt(Prompt::RenameWorkspace, name);
            }
            CloseWorkspace => {
                if self.peek.is_some() {
                    return self.say("an ephemeral session is in no workspace");
                }
                if let Some(c) = self.current.clone() {
                    self.mode = Mode::Confirm(Confirm::CloseWorkspace(c.on, c.space));
                }
            }
            Goto => {
                self.picker_cursor = self
                    .focused()
                    .and_then(|f| self.terms.iter().position(|t| t.address == f))
                    .unwrap_or(0);
                self.mode = Mode::Picker {
                    query: String::new(),
                    editing: false,
                    filter: None,
                };
            }
            ToggleSidebar => self.sidebar = !self.sidebar,
            Help => self.mode = Mode::Help,
            OpenSettings => self.open_settings(),
            CopyPicker => self.open_copy(false),
            CopyLast => self.open_copy(true),
            PasteImage => {
                if let Some(f) = self.focused() {
                    self.image_pending = Some((f, None));
                    self.say("reading the clipboard…");
                }
            }
            TogglePredict => {
                self.predict.enabled = !self.predict.enabled;
                self.settings.predict = self.predict.enabled;
                self.save_settings();
                self.predict.clear();
                self.say(if self.predict.enabled {
                    "predictive echo on"
                } else {
                    "predictive echo off"
                });
            }
            NextWaiting => {
                let list = self.waiting_list();
                match list.first() {
                    Some(a) => {
                        let a = a.clone();
                        let left = list.len() - 1;
                        self.reveal(&a);
                        if left > 0 {
                            self.say(format!("{left} more waiting · ctrl+b a"));
                        }
                    }
                    None => self.say("nobody is waiting for you"),
                }
            }
            ToggleMouse => {
                let on = !self.mouse;
                self.set_mouse(on);
                self.settings.mouse = on;
                self.save_settings();
                self.say(if on {
                    "mouse on"
                } else {
                    "mouse off: select text with the mouse, ctrl+b m turns it back on"
                });
            }
            SendPrefix => self.forward(&[0x02]),
            Cancel => {}
        }
    }

    fn activate(&mut self, r: TabRef) {
        if self.current.as_ref() != Some(&r) || self.peek.is_some() {
            self.peek = None;
            self.zoomed = None;
            self.current = Some(r);
            self.predict.clear();
            self.relayout();
        }
    }

    fn current_row(&self) -> Option<usize> {
        if let Some(p) = &self.peek {
            return self
                .rows
                .iter()
                .position(|r| matches!(r, Row::Loose(i) if &self.terms[*i].address == p));
        }
        let c = self.current.as_ref()?;
        let focused = self.focused();
        let in_current = |si: usize, ti: usize| {
            let s = &self.spaces[si];
            s.on == c.on && s.id == c.space && s.tabs[ti].id == c.tab
        };
        let pane = self.rows.iter().position(|row| match row {
            Row::Pane(si, ti, pi) => {
                in_current(*si, *ti)
                    && focused.as_ref() == self.spaces[*si].tabs[*ti].terminals.get(*pi)
            }
            _ => false,
        });
        pane.or_else(|| {
            self.rows
                .iter()
                .position(|row| matches!(row, Row::Tab(si, ti) if in_current(*si, *ti)))
        })
    }

    fn leave_peek(&mut self) -> bool {
        if self.peek.take().is_some() {
            self.zoomed = None;
            self.predict.clear();
            true
        } else {
            false
        }
    }

    fn step_tab(&mut self, delta: isize) {
        if self.leave_peek() {
            // Back to the tab you were in.
            self.relayout();
            return;
        }
        let Some(c) = self.current.clone() else {
            return;
        };
        let Some(s) = self.spaces.iter().find(|s| s.on == c.on && s.id == c.space) else {
            return;
        };
        let n = s.tabs.len();
        if n < 2 {
            return;
        }
        let i = s.tabs.iter().position(|t| t.id == c.tab).unwrap_or(0) as isize;
        let t = s.tabs[(i + delta).rem_euclid(n as isize) as usize]
            .id
            .clone();
        self.activate(TabRef {
            on: c.on,
            space: c.space,
            tab: t,
        });
    }

    /// The pane next to the focused one in direction `d`.
    fn neighbor(&self, d: Dir) -> Option<String> {
        let f = self.focused()?;
        let (_, fr) = self.placed.iter().find(|(a, _)| *a == f)?;
        let (fcx, fcy) = (
            fr.x as i32 + fr.width as i32 / 2,
            fr.y as i32 + fr.height as i32 / 2,
        );
        self.placed
            .iter()
            .filter(|(a, _)| *a != f)
            .filter(|(_, r)| {
                let overlap_y = r.y < fr.y + fr.height && fr.y < r.y + r.height;
                let overlap_x = r.x < fr.x + fr.width && fr.x < r.x + r.width;
                match d {
                    Dir::Left => r.x + r.width <= fr.x && overlap_y,
                    Dir::Right => r.x >= fr.x + fr.width && overlap_y,
                    Dir::Up => r.y + r.height <= fr.y && overlap_x,
                    Dir::Down => r.y >= fr.y + fr.height && overlap_x,
                }
            })
            .min_by_key(|(_, r)| {
                let (cx, cy) = (
                    r.x as i32 + r.width as i32 / 2,
                    r.y as i32 + r.height as i32 / 2,
                );
                (cx - fcx).abs() + (cy - fcy).abs()
            })
            .map(|(a, _)| a.clone())
    }

    // ----- layout edits ---------------------------------------------------

    /// Changes `on`'s layout. Starts from the copy last read (one round trip
    /// less to a slow machine); the core's version check catches a copy that
    /// is out of date, and then it is read again.
    fn edit_doc(&mut self, on: &Option<String>, mut f: impl FnMut(&mut Value) -> Edit) -> bool {
        let mut cached = self.docs.get(on).cloned();
        for _ in 0..3 {
            let from_cache = cached.is_some();
            let (version, value) = match cached.take() {
                Some(c) => c,
                None => {
                    let read = self
                        .conn
                        .call("doc.get", json!({"name": layout::DOC, "on": on}));
                    let Some(r) = self.report(read) else {
                        return false;
                    };
                    (r["version"].as_u64().unwrap_or(0), r["value"].clone())
                }
            };
            let mut value = if value.is_null() {
                layout::empty_doc()
            } else {
                value
            };
            match f(&mut value) {
                Edit::Applied => {}
                Edit::Noop => return false,
                Edit::Missing => {
                    if from_cache {
                        // Maybe only our copy lacks what it looks for.
                        continue;
                    }
                    return false;
                }
            }
            match self.conn.call(
                "doc.set",
                json!({"name": layout::DOC, "on": on, "value": value, "version": version}),
            ) {
                Ok(r) => {
                    let version = r["version"].as_u64().unwrap_or(version + 1);
                    self.docs.insert(on.clone(), (version, value));
                    self.want_list();
                    self.model_changed();
                    return true;
                }
                Err(e) if format!("{e:#}").contains("conflict") => continue,
                Err(e) => {
                    self.say(format!("{e:#}"));
                    return false;
                }
            }
        }
        self.say("the layout kept changing under us; try again");
        false
    }

    /// Starts a shell on `on` in `cwd`; returns its id on that machine.
    fn spawn_shell(&mut self, on: &Option<String>, cwd: Option<String>) -> Option<String> {
        let mut params = json!({
            "argv": [],
            "no_parent": true,
            "outlive_parent": true,
            "env": {"TERM": "xterm-256color", "COLORTERM": "truecolor", "TERM_PROGRAM": "hc-tui"},
        });
        if let Some(cwd) = cwd.filter(|c| !c.is_empty()) {
            params["cwd"] = Value::String(cwd);
        }
        if let Some(m) = on {
            params["on"] = Value::String(m.clone());
        }
        let r = self.conn.call("terminal.run", params);
        let result = self.report(r)?;
        let facts = if result["address"].is_string() {
            &result
        } else {
            &result["terminal"]
        };
        let id = unqualify(on, facts["address"].as_str()?).to_string();
        // Known at once, not only when the next list comes (seconds away when
        // a machine is slow).
        let mut term = Term::from_json(facts);
        term.address = qualify(on, &id);
        term.on = on.clone();
        if self.term(&term.address).is_none() {
            self.spawned.insert(term.address.clone(), Instant::now());
            self.terms.push(term);
        }
        self.want_list();
        Some(id)
    }

    /// The home folder on `on`: where a shell starts when no pane says
    /// otherwise. Another machine is asked once; an answer that did not come
    /// is asked for again next time.
    fn home_on(&mut self, on: &Option<String>) -> Option<String> {
        let Some(machine) = on else {
            return crate::home::local();
        };
        if let Some(known) = self.homes.get(machine) {
            return Some(known.clone());
        }
        for argv in crate::home::probes() {
            let asked = self.conn.call(
                "machine.exec",
                json!({"argv": argv, "on": machine, "timeout": 5}),
            );
            // A machine without that program refuses; the next probe is for it.
            let Ok(r) = asked else { continue };
            if r["code"] != 0 {
                continue;
            }
            let out = crate::copy::b64decode(r["stdout"].as_str().unwrap_or(""));
            if let Some(found) = crate::home::parse(&out) {
                self.homes.insert(machine.clone(), found.clone());
                return Some(found);
            }
        }
        None
    }

    fn focused_cwd(&self) -> Option<String> {
        let f = self.focused()?;
        self.term(&f).map(|t| t.cwd.clone())
    }

    fn new_tab(&mut self) {
        if self.leave_peek() {
            // The new tab goes beside the tab you were in, not the ephemeral session.
            self.relayout();
        }
        let Some(c) = self.current.clone() else {
            // No layout yet: a first workspace.
            self.new_workspace("main".into(), None);
            return;
        };
        let folder = self.current_tab().map(|(s, _)| s.folder.clone());
        let cwd = self
            .focused_cwd()
            .or(folder)
            .filter(|c| !c.is_empty())
            .or_else(|| self.home_on(&c.on));
        let Some(id) = self.spawn_shell(&c.on, cwd) else {
            return;
        };
        let new_tab = layout::tab("", &id);
        let tab_id = new_tab["id"].as_str().unwrap_or("").to_string();
        let space = c.space.clone();
        if self.edit_doc(&c.on, |doc| {
            let Some(s) = layout::find_space(doc, &space) else {
                return Edit::Missing;
            };
            if !s["tabs"].is_array() {
                s["tabs"] = json!([]);
            }
            s["tabs"].as_array_mut().unwrap().push(new_tab.clone());
            Edit::Applied
        }) {
            self.activate(TabRef {
                on: c.on.clone(),
                space: c.space,
                tab: tab_id,
            });
            self.set_focus(&qualify(&c.on, &id));
            self.relayout();
        }
    }

    /// Machines a workspace can be made on: this one, then the connected ones.
    pub fn workspace_machines(&self) -> Vec<Option<String>> {
        let mut all = vec![None];
        all.extend(
            self.machines
                .iter()
                .filter(|(_, s)| s == "connected")
                .map(|(n, _)| Some(n.clone())),
        );
        all
    }

    fn new_workspace(&mut self, name: String, on: Option<String>) {
        // The focused pane's folder only means something on its own machine.
        let focused_on = self
            .focused()
            .and_then(|f| self.term(&f).map(|t| t.on.clone()));
        let here = focused_on.is_some_and(|m| m == on);
        let cwd = self
            .focused_cwd()
            .filter(|c| here && !c.is_empty())
            .or_else(|| self.home_on(&on));
        let Some(id) = self.spawn_shell(&on, cwd.clone()) else {
            return;
        };
        let tab = layout::tab("", &id);
        let tab_id = tab["id"].as_str().unwrap_or("").to_string();
        let sp = layout::space(&name, cwd.as_deref().unwrap_or(""), tab);
        let space_id = sp["id"].as_str().unwrap_or("").to_string();
        if self.edit_doc(&on, |doc| {
            layout::spaces_mut(doc).push(sp.clone());
            Edit::Applied
        }) {
            self.activate(TabRef {
                on: on.clone(),
                space: space_id,
                tab: tab_id,
            });
            self.set_focus(&qualify(&on, &id));
            self.relayout();
        }
    }

    fn split(&mut self, axis: &str) {
        if self.peek.is_some() {
            return self.say("an ephemeral session is in no tab, so it has no splits");
        }
        let (Some(c), Some(f)) = (self.current.clone(), self.focused()) else {
            self.new_tab();
            return;
        };
        let target = unqualify(&c.on, &f).to_string();
        let cwd = self.focused_cwd();
        let Some(id) = self.spawn_shell(&c.on, cwd) else {
            return;
        };
        let (space, tab) = (c.space.clone(), c.tab.clone());
        self.zoomed = None;
        if self.edit_doc(&c.on, |doc| {
            if layout::find_tab(doc, &space, &tab)
                .is_some_and(|t| layout::split(&mut t["root"], &target, &id, axis))
            {
                Edit::Applied
            } else {
                Edit::Missing
            }
        }) {
            self.set_focus(&qualify(&c.on, &id));
            self.relayout();
        }
    }

    fn swap(&mut self, d: Dir) {
        let (Some(c), Some(f), Some(n)) = (self.current.clone(), self.focused(), self.neighbor(d))
        else {
            return;
        };
        let (a, b) = (
            unqualify(&c.on, &f).to_string(),
            unqualify(&c.on, &n).to_string(),
        );
        let (space, tab) = (c.space.clone(), c.tab.clone());
        self.edit_doc(&c.on, |doc| match layout::find_tab(doc, &space, &tab) {
            Some(t) => {
                layout::swap(&mut t["root"], &a, &b);
                Edit::Applied
            }
            None => Edit::Missing,
        });
    }

    fn resize_key(&mut self, key: Key) {
        let (axis, delta) = match key {
            Key::Char('h') | Key::Left => ("row", -1.0),
            Key::Char('l') | Key::Right => ("row", 1.0),
            Key::Char('k') | Key::Up => ("column", -1.0),
            Key::Char('j') | Key::Down => ("column", 1.0),
            _ => {
                self.mode = Mode::Normal;
                return;
            }
        };
        let (Some(c), Some(f)) = (self.current.clone(), self.focused()) else {
            return;
        };
        let target = unqualify(&c.on, &f).to_string();
        let (space, tab) = (c.space.clone(), c.tab.clone());
        self.edit_doc(&c.on, |doc| match layout::find_tab(doc, &space, &tab) {
            Some(t) => {
                if layout::resize(&mut t["root"], &target, axis, delta) {
                    Edit::Applied
                } else {
                    Edit::Noop
                }
            }
            None => Edit::Missing,
        });
    }

    /// Removes a terminal's block from its tab; drops the tab (and the space)
    /// when nothing is left.
    fn unplace(&mut self, on: &Option<String>, space: &str, tab: &str, local_id: &str) {
        self.edit_doc(on, |doc| {
            if unplace_in(doc, space, tab, local_id) {
                Edit::Applied
            } else {
                Edit::Missing
            }
        });
    }

    /// Shows an ephemeral session on its own, without putting it in a tab (or
    /// leaving for another machine's tab). The tab you were in comes back with
    /// `prefix n/p`, or by picking any tab.
    fn open_ephemeral(&mut self, address: &str) {
        self.peek = Some(address.to_string());
        self.zoomed = None;
        self.predict.clear();
        self.attention.remove(address);
        self.relayout();
    }

    fn adopt(&mut self, term_index: usize) {
        let t = self.terms[term_index].clone();
        if t.ephemeral {
            return self.open_ephemeral(&t.address);
        }
        let on = t.on.clone();
        let id = unqualify(&on, &t.address).to_string();
        let new_tab = layout::tab("", &id);
        let tab_id = new_tab["id"].as_str().unwrap_or("").to_string();
        // Into the current space when it is on the same machine, else that machine's first, else a new one.
        let space = self
            .current
            .as_ref()
            .filter(|c| c.on == on)
            .map(|c| c.space.clone())
            .or_else(|| {
                self.spaces
                    .iter()
                    .find(|s| s.on == on)
                    .map(|s| s.id.clone())
            });
        let fresh = layout::space("hc", "", new_tab.clone());
        let space_id = space
            .clone()
            .unwrap_or_else(|| fresh["id"].as_str().unwrap_or("").to_string());
        if self.edit_doc(&on, |doc| {
            match &space {
                Some(sid) => match layout::find_space(doc, sid) {
                    Some(s) => {
                        if !s["tabs"].is_array() {
                            s["tabs"] = json!([]);
                        }
                        s["tabs"].as_array_mut().unwrap().push(new_tab.clone());
                    }
                    None => return Edit::Missing,
                },
                None => layout::spaces_mut(doc).push(fresh.clone()),
            }
            Edit::Applied
        }) {
            self.activate(TabRef {
                on,
                space: space_id,
                tab: tab_id,
            });
            self.set_focus(&t.address);
            self.relayout();
        }
    }

    /// `--attach`: a terminal by address or name.
    pub fn goto(&mut self, which: &str) {
        let address = self
            .terms
            .iter()
            .find(|t| t.address == which || t.name.as_deref() == Some(which))
            .map(|t| t.address.clone());
        match address {
            Some(a) => self.reveal(&a),
            None => self.say(format!("no terminal {which}")),
        }
    }

    /// Goes to wherever `address` is shown, or adopts it into a tab.
    fn reveal(&mut self, address: &str) {
        let found = self.spaces.iter().find_map(|s| {
            s.tabs
                .iter()
                .find(|t| t.terminals.iter().any(|a| a == address))
                .map(|t| TabRef {
                    on: s.on.clone(),
                    space: s.id.clone(),
                    tab: t.id.clone(),
                })
        });
        match found {
            Some(r) => {
                self.activate(r);
                self.set_focus(address);
                self.relayout();
            }
            None => {
                if let Some(i) = self.terms.iter().position(|t| t.address == address) {
                    self.adopt(i);
                }
            }
        }
    }

    fn navigate_key(&mut self, key: Key) {
        if self.rows.is_empty() {
            self.nav_cursor = 0;
            if matches!(key, Key::Esc | Key::Ctrl('[') | Key::Char('q')) {
                self.mode = Mode::Normal;
            }
            return;
        }
        self.nav_cursor = self.nav_cursor.min(self.rows.len() - 1);
        let selectable = |r: &Row| matches!(r, Row::Tab(..) | Row::Pane(..) | Row::Loose(_));
        let step = |app: &App, from: usize, down: bool| -> usize {
            let mut i = from;
            loop {
                if down {
                    if i + 1 >= app.rows.len() {
                        return from;
                    }
                    i += 1;
                } else {
                    if i == 0 {
                        return from;
                    }
                    i -= 1;
                }
                if selectable(&app.rows[i]) {
                    return i;
                }
            }
        };
        if !self.rows.get(self.nav_cursor).is_some_and(selectable) {
            let next = step(self, self.nav_cursor, true);
            self.nav_cursor = if self.rows.get(next).is_some_and(selectable) {
                next
            } else {
                step(self, self.nav_cursor, false)
            };
        }
        match key {
            Key::Char('j') | Key::Down => self.nav_cursor = step(self, self.nav_cursor, true),
            Key::Char('k') | Key::Up => self.nav_cursor = step(self, self.nav_cursor, false),
            Key::PageDown | Key::PageUp => {
                // A sidebar's height at a time, less one row to keep your place.
                let page = (self.sidebar_view.get().0.height as usize)
                    .saturating_sub(1)
                    .max(1);
                let down = key == Key::PageDown;
                let from = self.nav_cursor;
                while self.nav_cursor.abs_diff(from) < page {
                    let next = step(self, self.nav_cursor, down);
                    if next == self.nav_cursor {
                        break;
                    }
                    self.nav_cursor = next;
                }
            }
            Key::Char('g') | Key::Home => {
                if let Some(i) = self.rows.iter().position(selectable) {
                    self.nav_cursor = i;
                }
            }
            Key::Char('G') | Key::End => {
                if let Some(i) = self.rows.iter().rposition(selectable) {
                    self.nav_cursor = i;
                }
            }
            Key::Left | Key::Right | Key::Char('h') | Key::Char('l') => {
                // First tab of the previous/next workspace, no wrapping.
                let forward = matches!(key, Key::Right | Key::Char('l'));
                let space_of = |r: &Row| match r {
                    Row::Tab(si, _) | Row::Pane(si, _, _) => Some(*si),
                    _ => None,
                };
                let here = self.rows.get(self.nav_cursor).and_then(space_of);
                let target = if forward {
                    (self.nav_cursor + 1..self.rows.len())
                        .find(|&i| selectable(&self.rows[i]) && space_of(&self.rows[i]) != here)
                } else {
                    (0..self.nav_cursor)
                        .rev()
                        .find(|&i| selectable(&self.rows[i]) && space_of(&self.rows[i]) != here)
                        .map(|end| {
                            let prev = space_of(&self.rows[end]);
                            (0..=end)
                                .find(|&i| {
                                    selectable(&self.rows[i]) && space_of(&self.rows[i]) == prev
                                })
                                .unwrap_or(end)
                        })
                };
                if let Some(t) = target {
                    self.nav_cursor = t;
                }
            }
            Key::Enter => {
                self.mode = Mode::Normal;
                match self.rows.get(self.nav_cursor).cloned() {
                    Some(Row::Tab(si, ti)) => {
                        let s = &self.spaces[si];
                        let r = TabRef {
                            on: s.on.clone(),
                            space: s.id.clone(),
                            tab: s.tabs[ti].id.clone(),
                        };
                        self.activate(r);
                    }
                    Some(Row::Pane(si, ti, pi)) => {
                        if let Some(a) = self.spaces[si].tabs[ti].terminals.get(pi).cloned() {
                            self.reveal(&a);
                        }
                    }
                    Some(Row::Loose(i)) => self.adopt(i),
                    _ => {}
                }
            }
            Key::Esc | Key::Ctrl('[') | Key::Char('q') => self.mode = Mode::Normal,
            _ => {}
        }
    }

    /// Section header in the goto picker (`prefix g`).
    pub fn picker_section(&self, term: &Term) -> String {
        if let Some(p) = self.place_of(&term.address) {
            return p.rsplit_once(" › ").map(|x| x.0.to_string()).unwrap_or(p);
        }
        if term.ephemeral {
            format!("{} · ephemeral", self.machine_name(&term.on))
        } else {
            "unplaced".into()
        }
    }

    pub fn picker_matches(&self) -> Vec<usize> {
        let Mode::Picker { query, filter, .. } = &self.mode else {
            return Vec::new();
        };
        let q = query.to_lowercase();
        let mut out: Vec<usize> = (0..self.terms.len())
            .filter(|&i| {
                let t = &self.terms[i];
                let status_ok = match filter {
                    Some('b') => t.status == "blocked",
                    Some('w') => t.status == "working",
                    Some('i') => t.status == "idle",
                    Some('d') => t.status == "done",
                    _ => true,
                };
                let place = self
                    .place_of(&t.address)
                    .unwrap_or_else(|| self.picker_section(t));
                let text = format!(
                    "{} {} {} {} {}",
                    t.display(),
                    t.app,
                    place,
                    t.cwd,
                    t.address
                )
                .to_lowercase();
                t.live && status_ok && (q.is_empty() || text.contains(&q))
            })
            .collect();
        out.sort_by_key(|&i| {
            let t = &self.terms[i];
            match self.place_of(&t.address) {
                Some(p) => (0u8, p),
                None if t.ephemeral => (1u8, self.picker_section(t)),
                None => (2u8, "~".into()),
            }
        });
        out
    }

    /// "machine · workspace › tab" for a terminal, if a layout shows it.
    pub fn place_of(&self, address: &str) -> Option<String> {
        self.spaces.iter().find_map(|s| {
            s.tabs
                .iter()
                .position(|t| t.terminals.iter().any(|a| a == address))
                .map(|ti| {
                    let tab = &s.tabs[ti];
                    let tab_name = if tab.name.is_empty() {
                        format!("tab {}", ti + 1)
                    } else {
                        tab.name.clone()
                    };
                    format!(
                        "{} · {} › {}",
                        self.machine_name(&s.on),
                        s.label(),
                        tab_name
                    )
                })
        })
    }

    fn picker_key(&mut self, key: Key) {
        let Mode::Picker {
            mut query,
            editing,
            mut filter,
        } = self.mode.clone()
        else {
            return;
        };
        let matches = self.picker_matches();
        let pos = matches
            .iter()
            .position(|&i| i == self.picker_cursor)
            .unwrap_or(0);
        let go = |app: &mut App, p: usize| {
            if let Some(&i) = matches.get(p) {
                app.picker_cursor = i;
            }
        };
        match key {
            Key::Esc | Key::Ctrl('[') => {
                self.mode = if editing {
                    Mode::Picker {
                        query,
                        editing: false,
                        filter,
                    }
                } else {
                    Mode::Normal
                };
                return;
            }
            Key::Enter => {
                self.mode = Mode::Normal;
                if let Some(&i) = matches.get(pos) {
                    let a = self.terms[i].address.clone();
                    self.reveal(&a);
                }
                return;
            }
            Key::Down => go(self, (pos + 1).min(matches.len().saturating_sub(1))),
            Key::Up => go(self, pos.saturating_sub(1)),
            Key::Backspace if editing => {
                query.pop();
            }
            Key::Ctrl('u') if editing => query.clear(),
            Key::Char(c) if editing => query.push(c),
            Key::Char('/') => {
                self.mode = Mode::Picker {
                    query,
                    editing: true,
                    filter,
                };
                return;
            }
            Key::Char('j') => go(self, (pos + 1).min(matches.len().saturating_sub(1))),
            Key::Char('k') => go(self, pos.saturating_sub(1)),
            Key::Char(c @ ('b' | 'w' | 'i' | 'd')) => filter = Some(c),
            Key::Char('a') => filter = None,
            Key::Left | Key::Right => {
                let place = |i: usize| self.picker_section(&self.terms[i]);
                if let Some(&cur) = matches.get(pos) {
                    let here = place(cur);
                    let target = if key == Key::Right {
                        matches[pos..].iter().copied().find(|&i| place(i) != here)
                    } else {
                        matches[..pos]
                            .iter()
                            .rev()
                            .copied()
                            .find(|&i| place(i) != here)
                            .map(|end| {
                                let prev = place(end);
                                matches
                                    .iter()
                                    .copied()
                                    .find(|&i| place(i) == prev)
                                    .unwrap_or(end)
                            })
                    };
                    if let Some(t) = target {
                        self.picker_cursor = t;
                    }
                }
            }
            _ => {}
        }
        self.mode = Mode::Picker {
            query,
            editing,
            filter,
        };
        let fresh = self.picker_matches();
        if !fresh.contains(&self.picker_cursor)
            && let Some(&first) = fresh.first()
        {
            self.picker_cursor = first;
        }
    }

    fn prompt_key(&mut self, kind: Prompt, mut text: String, key: Key) {
        if let (Prompt::NewWorkspace(on), Key::Tab | Key::Down | Key::BackTab | Key::Up) =
            (&kind, key)
        {
            let all = self.workspace_machines();
            let at = all.iter().position(|m| m == on).unwrap_or(0);
            let step = if matches!(key, Key::Tab | Key::Down) {
                1
            } else {
                all.len() - 1
            };
            let next = all[(at + step) % all.len()].clone();
            self.mode = Mode::Prompt(Prompt::NewWorkspace(next), text);
            return;
        }
        match key {
            Key::Esc | Key::Ctrl('[') | Key::Ctrl('c') => self.mode = Mode::Normal,
            Key::Enter => {
                self.mode = Mode::Normal;
                self.prompt_done(kind, text.trim().to_string());
            }
            Key::Backspace | Key::Ctrl('h') => {
                text.pop();
                self.mode = Mode::Prompt(kind, text);
            }
            Key::Ctrl('u') => self.mode = Mode::Prompt(kind, String::new()),
            Key::Ctrl('w') => {
                let cut = text.trim_end().rfind(' ').map(|i| i + 1).unwrap_or(0);
                text.truncate(cut);
                self.mode = Mode::Prompt(kind, text);
            }
            Key::Char(c) => {
                text.push(c);
                self.mode = Mode::Prompt(kind, text);
            }
            _ => self.mode = Mode::Prompt(kind, text),
        }
    }

    fn prompt_done(&mut self, kind: Prompt, text: String) {
        match kind {
            Prompt::RenameTab => {
                let Some(c) = self.current.clone() else {
                    return;
                };
                self.edit_doc(&c.on, |doc| match layout::find_tab(doc, &c.space, &c.tab) {
                    Some(t) => {
                        t["name"] = Value::String(text.clone());
                        Edit::Applied
                    }
                    None => Edit::Missing,
                });
            }
            Prompt::NewWorkspace(on) => {
                if !text.is_empty() {
                    self.new_workspace(text, on);
                }
            }
            Prompt::RenameWorkspace => {
                let Some(c) = self.current.clone() else {
                    return;
                };
                self.edit_doc(&c.on, |doc| match layout::find_space(doc, &c.space) {
                    Some(s) => {
                        s["name"] = Value::String(text.clone());
                        Edit::Applied
                    }
                    None => Edit::Missing,
                });
            }
        }
    }

    fn kill(&mut self, address: &str) {
        let r = self
            .conn
            .call("terminal.kill", json!({"terminal": address}));
        if let Err(e) = r {
            // Already gone is fine: we only want it out of the layout.
            if !format!("{e:#}").contains("not_found") {
                self.say(format!("{e:#}"));
            }
        }
    }

    fn confirmed(&mut self, what: Confirm) {
        match what {
            Confirm::ClosePane(address) => {
                if self.peek.as_deref() == Some(address.as_str()) {
                    // In no tab: ending it is all (it is removed once it exits).
                    self.kill(&address);
                    self.leave_peek();
                    self.relayout();
                    return;
                }
                self.kill(&address);
                let Some(c) = self.current.clone() else {
                    return;
                };
                if !self
                    .tab(&c)
                    .is_some_and(|(_, t)| t.terminals.iter().any(|a| a == &address))
                {
                    return;
                }
                let id = unqualify(&c.on, &address).to_string();
                self.zoomed = None;
                self.unplace(&c.on, &c.space, &c.tab, &id);
            }
            Confirm::CloseTab(r) => {
                let terms = self
                    .tab(&r)
                    .map(|(_, t)| t.terminals.clone())
                    .unwrap_or_default();
                for a in &terms {
                    self.kill(a);
                }
                let (space, tab) = (r.space.clone(), r.tab.clone());
                self.edit_doc(&r.on, |doc| {
                    let Some(s) = layout::find_space(doc, &space) else {
                        return Edit::Missing;
                    };
                    if let Some(tabs) = s["tabs"].as_array_mut() {
                        tabs.retain(|t| t["id"].as_str() != Some(tab.as_str()));
                    }
                    Edit::Applied
                });
            }
            Confirm::CloseWorkspace(on, space) => {
                let terms: Vec<String> = self
                    .spaces
                    .iter()
                    .filter(|s| s.on == on && s.id == space)
                    .flat_map(|s| s.tabs.iter().flat_map(|t| t.terminals.clone()))
                    .collect();
                for a in &terms {
                    self.kill(a);
                }
                self.edit_doc(&on, |doc| {
                    layout::spaces_mut(doc).retain(|s| s["id"].as_str() != Some(space.as_str()));
                    Edit::Applied
                });
            }
        }
    }

    pub fn doc_errors(&self) -> &[String] {
        &self.doc_errors
    }
}

/// Removes a terminal's block from its tab in a layout doc; drops the tab (and
/// the space) when nothing is left. False when it was not there.
fn unplace_in(doc: &mut Value, space: &str, tab: &str, local_id: &str) -> bool {
    let Some(s) = layout::find_space(doc, space) else {
        return false;
    };
    let Some(tabs) = s["tabs"].as_array_mut() else {
        return false;
    };
    let Some(ti) = tabs.iter().position(|t| t["id"].as_str() == Some(tab)) else {
        return false;
    };
    if !layout::remove(&mut tabs[ti]["root"], local_id) {
        return false;
    }
    let mut left = Vec::new();
    layout::terminals(&tabs[ti]["root"], &mut left);
    if left.is_empty() {
        tabs.remove(ti);
    }
    if tabs.is_empty() {
        let spaces = layout::spaces_mut(doc);
        spaces.retain(|x| x["id"].as_str() != Some(space));
    }
    true
}

fn contains(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_protocol_requests_are_tracked() {
        let mut p = vt100::Parser::new_with_callbacks(nz(5), nz(20), 0, Clip::default());
        assert!(!p.callbacks().wants_csi_u());
        // What Claude Code sends on start, then on exit.
        p.process(b"\x1b[>5u\x1b[=5;1u");
        assert!(p.callbacks().wants_csi_u());
        p.process(b"\x1b[=4;3u");
        assert_eq!(p.callbacks().keyboard, [1]);
        p.process(b"\x1b[<u");
        assert!(!p.callbacks().wants_csi_u());
        assert_eq!(keys::plain_enter(keys::CTRL_ENTER), Some(&b"\n"[..]));
        assert_eq!(keys::plain_enter(b"\r"), None);
    }

    #[test]
    fn programs_clipboard_requests_are_caught() {
        let mut p = vt100::Parser::new_with_callbacks(nz(5), nz(20), 0, Clip::default());
        p.process(b"hi\x1b]52;c;aGVsbG8=\x07there");
        assert_eq!(
            p.callbacks_mut().pending.take().as_deref(),
            Some(&b"hello"[..])
        );
        assert!(p.screen().contents().contains("hithere"));
        // A program asking to read the clipboard gets nothing.
        p.process(b"\x1b]52;c;?\x07");
        assert!(p.callbacks_mut().pending.is_none());
    }

    #[test]
    fn ephemeral_sessions_are_known_by_their_label() {
        assert!(is_ephemeral(&json!({"ephemeral": "1"})));
        assert!(is_ephemeral(&json!({"ephemeral": "true", "x": "y"})));
        assert!(!is_ephemeral(&json!({"ephemeral": "0"})));
        assert!(!is_ephemeral(&json!({})));
        assert!(!is_ephemeral(&Value::Null));
        let t = Term::from_json(
            &json!({"address": "pi/t4", "state": "live", "labels": {"ephemeral": "1"}}),
        );
        assert!(t.ephemeral);
    }

    #[test]
    fn an_ended_session_leaves_its_tab_and_empty_ones_go() {
        let mut first = layout::tab("", "t1");
        layout::split(&mut first["root"], "t1", "t2", "row");
        let mut doc = layout::empty_doc();
        let sp = layout::space("work", "", first);
        let (space, tab) = (
            sp["id"].as_str().unwrap().to_string(),
            sp["tabs"][0]["id"].as_str().unwrap().to_string(),
        );
        layout::spaces_mut(&mut doc).push(sp);
        assert!(unplace_in(&mut doc, &space, &tab, "t2"));
        let mut left = Vec::new();
        layout::terminals(&doc["spaces"][0]["tabs"][0]["root"], &mut left);
        assert_eq!(left, vec!["t1".to_string()]);
        assert!(!unplace_in(&mut doc, &space, &tab, "t9"));
        // The last one: the tab and its space go too.
        assert!(unplace_in(&mut doc, &space, &tab, "t1"));
        assert_eq!(doc["spaces"].as_array().map(Vec::len), Some(0));
    }

    fn test_pane() -> Pane {
        Pane::new(
            vt100::Parser::new_with_callbacks(nz(5), nz(30), 0, Clip::default()),
            (30, 5),
        )
    }

    #[test]
    fn marked_redraws_show_whole() {
        let mut p = test_pane();
        p.feed(b"old\x1b[?20", true);
        // The begin mark split across reads is still found.
        p.feed(b"26h\x1b[2J\x1b[Hhalf", true);
        assert!(p.parser.screen().contents().contains("old"));
        assert!(p.held_until().is_some());
        p.feed(b" done\x1b[?2026", true);
        assert!(!p.parser.screen().contents().contains("half"));
        p.feed(b"l after", true);
        assert!(p.held_until().is_none());
        let shown = p.parser.screen().contents();
        assert!(shown.contains("half done after") && !shown.contains("old"));
    }

    #[test]
    fn held_redraw_is_shown_on_release_or_without_sync() {
        let mut p = test_pane();
        p.feed(b"\x1b[?2026hstuck", true);
        assert!(!p.parser.screen().contents().contains("stuck"));
        p.release();
        assert!(p.parser.screen().contents().contains("stuck"));
        let mut q = test_pane();
        q.feed(b"\x1b[?2026hnow", false);
        assert!(q.parser.screen().contents().contains("now"));
        assert!(q.held_until().is_none());
    }

    #[test]
    fn selection_joins_wrapped_rows() {
        let mut p = vt100::Parser::new(nz(5), nz(10), 0);
        p.process(b"abcdefghijklmno\r\nxyz");
        let sel = Selection {
            address: "t1".into(),
            rect: Rect::new(0, 0, 10, 5),
            start: (2, 2),
            end: (0, 0),
            dragging: false,
        };
        let (a, b) = sel.ordered();
        assert_eq!((a, b), ((0, 0), (2, 2)));
        assert!(sel.covers(1, 9) && !sel.covers(2, 3));
        let text = p.screen().contents_between(a.0, a.1, b.0, b.1 + 1);
        assert_eq!(text, "abcdefghijklmno\nxyz");
    }

    fn dummy_term(address: &str, ephemeral: bool) -> Term {
        Term {
            address: address.into(),
            on: address.split_once('/').map(|(m, _)| m.to_string()),
            name: None,
            title: String::new(),
            cwd: "/tmp".into(),
            status: "idle".into(),
            app: String::new(),
            live: true,
            ephemeral,
        }
    }

    #[test]
    fn navigate_does_not_panic_when_rows_shrink() {
        let mut app = App::new(Conn::dummy(), false);
        app.terms = vec![dummy_term("t1", false), dummy_term("t2", false)];
        app.rows = vec![Row::Rule, Row::Loose(0), Row::Loose(1)];
        app.mode = Mode::Navigate;
        app.nav_cursor = 20; // stale cursor after rows shrank
        app.navigate_key(Key::Up);
        assert!(app.nav_cursor < app.rows.len());
        app.nav_cursor = 20;
        app.navigate_key(Key::PageUp);
        assert!(app.nav_cursor < app.rows.len());
        app.nav_cursor = 20;
        app.navigate_key(Key::Left);
        assert!(app.nav_cursor < app.rows.len());
        app.rows.clear();
        app.navigate_key(Key::Up);
        assert_eq!(app.nav_cursor, 0);
        app.navigate_key(Key::Esc);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn batched_sidebar_wheel_events_accumulate() {
        let mut app = App::new(Conn::dummy(), false);
        app.rows = (0..30).map(|_| Row::Gap).collect();
        app.sidebar_view.set((Rect::new(0, 0, 20, 10), 0));
        let wheel_down = keys::Mouse {
            code: 65,
            x: 5,
            y: 5,
            release: false,
        };
        app.mouse_event(wheel_down);
        app.mouse_event(wheel_down);
        assert_eq!(app.sidebar_scroll.get(), Some(6));
    }

    #[test]
    fn sidebar_scroll_holds_when_rows_above_shift_and_nav_keeps_viewport() {
        let mut app = App::new(Conn::dummy(), false);
        app.no_attach = true;
        let tabs: Vec<Tab> = (0..20)
            .map(|i| Tab {
                id: format!("tb{i}"),
                name: format!("tab-{i}"),
                root: layout::tab("", &format!("t{i}"))["root"].clone(),
                terminals: vec![format!("t{i}")],
            })
            .collect();
        app.terms = (0..20)
            .map(|i| dummy_term(&format!("t{i}"), false))
            .collect();
        app.spaces = vec![Space {
            on: None,
            id: "sp1".into(),
            name: "work".into(),
            folder: String::new(),
            tabs,
        }];
        app.current = Some(TabRef {
            on: None,
            space: "sp1".into(),
            tab: "tb15".into(),
        });
        app.rebuild_rows();
        let backend = ratatui::backend::TestBackend::new(80, 12);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| crate::ui::draw(f, &app)).unwrap();

        // Scroll manually to top and then insert a row above the current tab.
        app.sidebar_scroll.set(Some(0));
        term.draw(|f| crate::ui::draw(f, &app)).unwrap();
        assert_eq!(app.sidebar_view.get().1, 0);
        app.rows.insert(1, Row::Gap);
        term.draw(|f| crate::ui::draw(f, &app)).unwrap();
        assert_eq!(app.sidebar_scroll.get(), Some(0));
        assert_eq!(app.sidebar_view.get().1, 0);

        // In Navigate mode, moving up within the visible viewport keeps offset steady.
        app.rebuild_rows();
        app.mode = Mode::Navigate;
        app.nav_cursor = 18;
        term.draw(|f| crate::ui::draw(f, &app)).unwrap();
        let offset_before = app.sidebar_view.get().1;
        assert!(offset_before > 0);
        app.navigate_key(Key::Up);
        term.draw(|f| crate::ui::draw(f, &app)).unwrap();
        assert_eq!(app.sidebar_view.get().1, offset_before);
    }

    #[test]
    fn peek_blocks_tab_and_workspace_actions_and_groups_picker() {
        let mut app = App::new(Conn::dummy(), false);
        app.no_attach = true;
        let t1 = dummy_term("t1", false);
        let eph = dummy_term("vps/t9", true);
        app.terms = vec![t1, eph];
        app.spaces = vec![Space {
            on: None,
            id: "sp1".into(),
            name: "work".into(),
            folder: String::new(),
            tabs: vec![Tab {
                id: "tb1".into(),
                name: "main".into(),
                root: layout::tab("main", "t1")["root"].clone(),
                terminals: vec!["t1".into()],
            }],
        }];
        app.current = Some(TabRef {
            on: None,
            space: "sp1".into(),
            tab: "tb1".into(),
        });
        assert_eq!(app.picker_section(&app.terms[1]), "vps · ephemeral");
        app.open_ephemeral("vps/t9");
        app.action(Action::Zoom);
        assert!(app.zoomed.is_none());
        app.action(Action::CloseTab);
        assert_eq!(app.mode, Mode::Normal);
        app.action(Action::RenameTab);
        assert_eq!(app.mode, Mode::Normal);
        app.action(Action::CloseWorkspace);
        assert_eq!(app.mode, Mode::Normal);
        app.action(Action::RenameWorkspace);
        assert_eq!(app.mode, Mode::Normal);
        app.step_tab(1);
        assert!(app.peek.is_none());
    }

    #[test]
    fn read_only_mode_skips_ephemeral_cleanup_and_pump_expires_async_calls() {
        let mut app = App::new(Conn::dummy(), false);
        app.no_attach = true;
        app.list_feed.fresh = Some(Instant::now());
        app.ephemeral_known.insert("t9".into());
        let doc = layout::space("work", "", layout::tab("eph", "t9"));
        let space_id = doc["id"].as_str().unwrap().to_string();
        let tab_id = doc["tabs"][0]["id"].as_str().unwrap().to_string();
        app.docs.insert(None, (1, json!({"spaces": [doc]})));
        app.spaces = vec![Space {
            on: None,
            id: space_id,
            name: "work".into(),
            folder: String::new(),
            tabs: vec![Tab {
                id: tab_id,
                name: "eph".into(),
                root: layout::tab("eph", "t9")["root"].clone(),
                terminals: vec!["t9".into()],
            }],
        }];
        app.clean_ended_ephemeral();
        assert!(app.cleaning.is_empty());
        assert_eq!(app.conn.pending_len(), 0);

        // Simulate expired cleaning and attaching calls; pump() evicts both.
        let expired = Instant::now() - feed::GIVE_UP - Duration::from_secs(1);
        let clean_id = app.conn.call_async("doc.set", json!({}));
        app.jobs
            .insert(clean_id, Job::DocSet(Some("vps".into()), Value::Null));
        app.cleaning.insert(Some("vps".into()), (clean_id, expired));
        let attach_id = app.conn.call_async("terminal.attach", json!({}));
        app.jobs.insert(attach_id, Job::Attach("vps/t1".into()));
        let mut pane = test_pane();
        pane.attaching = Some((attach_id, (30, 5), expired));
        app.panes.insert("vps/t1".into(), pane);
        assert_eq!(app.conn.pending_len(), 2);

        app.pump();
        assert!(app.cleaning.is_empty());
        assert!(app.clean_failed.contains_key(&Some("vps".into())));
        assert!(app.panes["vps/t1"].ended.is_some());
        assert!(app.panes["vps/t1"].attaching.is_none());
        assert!(!app.jobs.contains_key(&clean_id));
        assert!(!app.jobs.contains_key(&attach_id));
        assert_eq!(app.conn.pending_len(), 0);
    }
}
