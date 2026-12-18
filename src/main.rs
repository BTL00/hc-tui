//! hc-tui: an unofficial terminal UI for herdr-core (`hc`), with a herdr-style
//! sidebar, herdr's default keys, every machine `hc` knows, and predictive echo.

mod app;
mod copy;
mod feed;
mod hc;
mod home;
mod keys;
mod layout;
mod paste;
mod predict;
mod settings;
mod term_io;
mod theme;
mod ui;

use anyhow::Result;
use std::io::Write;
use std::sync::mpsc;
use std::time::Duration;

/// How long `--list` and `--snapshot` wait for every machine to answer.
const SETTLE: Duration = Duration::from_secs(10);

enum Event {
    Input(Vec<u8>),
    Core(hc::Incoming),
    /// `--probe`: a stand-in keystroke, sent at this moment.
    Probe(std::time::Instant),
}

const USAGE: &str = "hc-tui - terminal UI for herdr-core (hc)

Usage: hc-tui [--no-predict] [--no-mouse] [--attach <terminal>] [--list]

  --no-predict        start with predictive echo off (toggle: ctrl+b e)
  --no-mouse          start with the mouse off (toggle: ctrl+b m)
  --attach <t>        attach to this terminal first (t7, a name, machine/t7)
  --list              print machines, workspaces and tabs, then exit
  -V, --version       print the version

Environment: HC_TUI_HC=<path to hc>, HC_TUI_PREDICT=0, HC_TUI_MOUSE=0
Keys: herdr defaults, prefix ctrl+b. ctrl+b ? shows them all.";

fn main() {
    if let Err(e) = run() {
        eprintln!("hc-tui: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // Saved settings, then the environment, then flags (flags win for this run only).
    let (saved, settings_note) = settings::Settings::load();
    let env_on = |k: &str| std::env::var(k).ok().map(|v| v != "0");
    let mut predict = env_on("HC_TUI_PREDICT").unwrap_or(saved.predict);
    let mut mouse = env_on("HC_TUI_MOUSE").unwrap_or(saved.mouse);
    let mut first: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--no-predict" => predict = false,
            "--no-mouse" => mouse = false,
            "--attach" => first = args.next(),
            "--list" => return list(),
            // Undocumented: draw one frame as text (for checking layouts).
            "--snapshot" => return snapshot(args.next().as_deref()),
            // Undocumented: watch the model for a while without attaching to
            // anything, and say how long a keystroke would have waited.
            "--probe" => return probe(args.next().as_deref()),
            "-V" | "--version" => {
                println!("hc-tui {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => anyhow::bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }

    let hc_bin = hc::hc_binary();
    let (tx, rx) = mpsc::channel::<Event>();
    let (core_tx, core_rx) = mpsc::channel::<hc::Incoming>();
    let conn = hc::Conn::open(&hc_bin, core_tx.clone())?;
    let _events = hc::Events::open(&hc_bin, core_tx)?;
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for msg in core_rx {
                if tx.send(Event::Core(msg)).is_err() {
                    break;
                }
            }
        });
    }

    let mut terminal = ratatui::init();
    let raw = term_io::RawMode::enter();
    let mut edges = term_io::Edges::default();
    term_io::spawn_reader(tx, Event::Input);

    let mut app = app::App::new(conn, predict);
    app.settings = saved;
    if let Some(note) = settings_note {
        app.say(note);
    }
    app.set_mouse(mouse);
    let size = terminal.size()?;
    let (_, tab, _) = ui::areas(
        &app,
        ratatui::layout::Rect::new(0, 0, size.width, size.height),
    );
    app.set_area(tab);
    // Nothing waits here: the model comes in while the first frames are drawn.
    app.start();
    if let Some(t) = first {
        app.goto_when_known(t);
    }

    let result = (|| -> Result<()> {
        while !app.quit {
            let size = terminal.size()?;
            let (_, tab, _) = ui::areas(
                &app,
                ratatui::layout::Rect::new(0, 0, size.width, size.height),
            );
            app.set_area(tab);
            edges.set(match theme::by_name(&app.settings.theme).bg {
                ratatui::style::Color::Rgb(r, g, b) if app.settings.paint_edges => Some((r, g, b)),
                _ => None,
            });
            // Wrapped in synchronized output, so your terminal shows whole frames.
            let sync = app.settings.sync_redraws;
            if sync {
                write!(terminal.backend_mut(), "\x1b[?2026h")?;
            }
            terminal.draw(|f| ui::draw(f, &app))?;
            if sync {
                write!(terminal.backend_mut(), "\x1b[?2026l")?;
                terminal.backend_mut().flush()?;
            }
            if app.has_pending() {
                app.run_pending();
                continue;
            }
            match rx.recv_timeout(app.next_wake()) {
                Ok(ev) => handle(&mut app, ev),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            // Take everything already queued before drawing again.
            while let Ok(ev) = rx.try_recv() {
                handle(&mut app, ev);
                if app.quit {
                    break;
                }
            }
            app.tick();
        }
        Ok(())
    })();

    if app.mouse {
        term_io::set_mouse(false);
    }
    app.shutdown();
    // Before raw mode ends: the console must still understand escapes.
    drop(edges);
    drop(raw);
    ratatui::restore();
    result
}

/// `--snapshot [COLSxROWS] [settings]`: one frame drawn off-screen, printed as text.
fn snapshot(size: Option<&str>) -> Result<()> {
    let (w, h) = size
        .and_then(|s| s.split_once('x'))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .unwrap_or((120u16, 30u16));
    let (tx, rx) = mpsc::channel();
    let conn = hc::Conn::open(&hc::hc_binary(), tx)?;
    let mut app = app::App::new(conn, false);
    app.settings = settings::Settings::load().0;
    if std::env::args().any(|a| a == "settings") {
        app.open_settings();
    }
    let backend = ratatui::backend::TestBackend::new(w, h);
    let mut terminal = ratatui::Terminal::new(backend)?;
    let (_, tab, _) = ui::areas(&app, ratatui::layout::Rect::new(0, 0, w, h));
    app.set_area(tab);
    app.settle(&rx, SETTLE);
    // Let the attached panes paint.
    let wait = std::env::args()
        .find_map(|a| a.strip_prefix("wait=").and_then(|ms| ms.parse().ok()))
        .unwrap_or(1500);
    // `trace=<file>`: also write the panes' raw output there.
    let mut trace = std::env::args()
        .find_map(|a| a.strip_prefix("trace=").map(str::to_string))
        .map(std::fs::File::create)
        .transpose()?;
    let until = std::time::Instant::now() + Duration::from_millis(wait);
    while std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
        while let Ok(msg) = rx.try_recv() {
            if let (Some(file), hc::Incoming::Stream { data, .. }) = (trace.as_mut(), &msg) {
                file.write_all(data)?;
            }
            app.incoming(msg);
        }
        app.tick();
    }
    if let Some(t) = std::env::args().find_map(|a| a.strip_prefix("copy=").map(str::to_string)) {
        app.goto(&t);
        app.relayout();
        let started = std::time::Instant::now();
        app.open_copy(std::env::args().any(|a| a == "now"));
        app.run_pending();
        println!("loaded in {} ms", started.elapsed().as_millis());
        if let Some((msg, _)) = &app.message {
            println!("message: {msg}");
        }
    }
    // `keys=<terminal>:<hex>`: what you would type there, as raw bytes.
    if let Some(arg) = std::env::args().find_map(|a| a.strip_prefix("keys=").map(str::to_string))
        && let Some((t, hex)) = arg.split_once(':')
    {
        let bytes: Vec<u8> = (0..hex.len() / 2)
            .filter_map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok())
            .collect();
        app.goto(t);
        app.relayout();
        app.input(&bytes);
        pump_for(&mut app, &rx, Duration::from_millis(1500));
    }
    // `paste=<terminal>`: paste the clipboard image (or HC_TUI_PASTE_FILE) there.
    if let Some(t) = std::env::args().find_map(|a| a.strip_prefix("paste=").map(str::to_string)) {
        app.goto(&t);
        app.relayout();
        app.paste_focused_image();
        if let Some((msg, _)) = &app.message {
            println!("message: {msg}");
        }
        pump_for(&mut app, &rx, Duration::from_millis(2500));
    }
    terminal.draw(|f| ui::draw(f, &app))?;
    let buf = terminal.backend().buffer();
    for y in 0..h {
        let mut line = String::new();
        for x in 0..w {
            line.push_str(buf[(x, y)].symbol());
        }
        println!("{}", line.trim_end());
    }
    app.shutdown();
    Ok(())
}

/// Handles what comes from the core for `d` (answers, pane output), as the
/// event loop would.
fn pump_for(app: &mut app::App, rx: &mpsc::Receiver<hc::Incoming>, d: Duration) {
    let until = std::time::Instant::now() + d;
    while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(left.min(Duration::from_millis(20))) {
            Ok(msg) => app.incoming(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        app.tick();
    }
}

/// `--list`: the sidebar as text, no UI.
fn list() -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let conn = hc::Conn::open(&hc::hc_binary(), tx)?;
    let mut app = app::App::new(conn, false);
    // Only reads: no pane is attached.
    app.no_attach = true;
    app.settle(&rx, SETTLE);
    for e in app.doc_errors() {
        println!("! layout unavailable: {e}");
    }
    for row in &app.rows {
        match row {
            app::Row::Machine(name, state) => match app.health(name).note() {
                Some(note) => println!("💻 {name} ({state}, {note})"),
                None => println!("💻 {name} ({state})"),
            },
            app::Row::Space(si) => println!("  {}", app.spaces[*si].label()),
            app::Row::Tab(si, ti) => {
                let t = &app.spaces[*si].tabs[*ti];
                let terms: Vec<String> = t
                    .terminals
                    .iter()
                    .map(|a| match app.term(a) {
                        Some(x) => format!(
                            "{a} {} [{}]",
                            x.display(),
                            if x.live {
                                x.status.as_str()
                            } else {
                                "finished"
                            }
                        ),
                        None => format!("{a} (missing)"),
                    })
                    .collect();
                let name = if t.name.is_empty() {
                    format!("tab {}", ti + 1)
                } else {
                    t.name.clone()
                };
                println!("    {name}: {}", terms.join(", "));
            }
            app::Row::Pane(..) | app::Row::Gap | app::Row::Rule => {}
            app::Row::LooseHeader => println!("  (unplaced)"),
            app::Row::EphemeralHeader => println!("  (ephemeral)"),
            app::Row::Loose(i) => {
                let x = &app.terms[*i];
                println!("    {} {} [{}]", x.address, x.display(), x.status);
            }
        }
    }
    Ok(())
}

/// `--probe [SECS] [events=MS]`: runs the model as the UI does, drawing into
/// an off-screen buffer and attaching to nothing (it only reads), and says how
/// long a keystroke would have waited for the loop. A stand-in keystroke is
/// queued every 50 ms; `events=MS` adds a terminal change every MS ms, as busy
/// agents cause. Machines' health is printed when it changes.
fn probe(secs: Option<&str>) -> Result<()> {
    use std::time::Instant;
    let secs: u64 = secs.and_then(|s| s.parse().ok()).unwrap_or(60);
    let every: Option<u64> =
        std::env::args().find_map(|a| a.strip_prefix("events=").and_then(|ms| ms.parse().ok()));
    let hc_bin = hc::hc_binary();
    let (tx, rx) = mpsc::channel::<Event>();
    let (core_tx, core_rx) = mpsc::channel::<hc::Incoming>();
    let conn = hc::Conn::open(&hc_bin, core_tx.clone())?;
    let _events = hc::Events::open(&hc_bin, core_tx.clone())?;
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for msg in core_rx {
                if tx.send(Event::Core(msg)).is_err() {
                    break;
                }
            }
        });
    }
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(50));
                if tx.send(Event::Probe(Instant::now())).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(ms) = every {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(ms));
                let ev = hc::Event {
                    kind: "status".into(),
                    terminal: None,
                    data: serde_json::Value::Null,
                };
                if core_tx.send(hc::Incoming::Event(ev)).is_err() {
                    break;
                }
            }
        });
    }
    let mut app = app::App::new(conn, false);
    app.no_attach = true;
    let (w, h) = (160u16, 50u16);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h))?;
    let (_, tab, _) = ui::areas(&app, ratatui::layout::Rect::new(0, 0, w, h));
    app.set_area(tab);
    let started = Instant::now();
    app.start();
    let mut waits: Vec<Duration> = Vec::new();
    let mut shown = String::new();
    let end = started + Duration::from_secs(secs);
    while Instant::now() < end {
        terminal.draw(|f| ui::draw(f, &app))?;
        let first = match rx.recv_timeout(app.next_wake()) {
            Ok(ev) => Some(ev),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let queued: Vec<Event> = first.into_iter().chain(rx.try_iter()).collect();
        for ev in queued {
            match ev {
                Event::Probe(at) => waits.push(at.elapsed()),
                other => handle(&mut app, other),
            }
        }
        app.tick();
        let now: Vec<String> = app
            .machines
            .iter()
            .map(|(name, state)| match app.health(name).note() {
                Some(note) => format!("{name}: {state}, {note}"),
                None => format!("{name}: {state}"),
            })
            .collect();
        let remote = app.terms.iter().filter(|t| t.on.is_some()).count();
        let now = format!(
            "{} terminals ({remote} remote) · {}",
            app.terms.len(),
            now.join(" · ")
        );
        // Ages tick every second; print when the words change, not the numbers.
        let words: String = format!(
            "{} {}",
            remote,
            now.chars()
                .filter(|c| !c.is_ascii_digit())
                .collect::<String>()
        );
        if words != shown {
            println!("{:6.1}s  {now}", started.elapsed().as_secs_f32());
            shown = words;
        }
    }
    waits.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let at = |q: f64| {
        waits
            .get(((waits.len() as f64 - 1.0) * q).round() as usize)
            .map_or(0.0, |d| ms(*d))
    };
    let over = |limit: u64| {
        waits
            .iter()
            .filter(|d| **d > Duration::from_millis(limit))
            .count()
    };
    println!(
        "keystroke wait over {secs} s: n={} p50={:.1}ms p90={:.1}ms p99={:.1}ms max={:.1}ms; >100ms: {}, >500ms: {}, >1s: {}",
        waits.len(),
        at(0.5),
        at(0.9),
        at(0.99),
        waits.last().map_or(0.0, |d| ms(*d)),
        over(100),
        over(500),
        over(1000)
    );
    app.shutdown();
    Ok(())
}

fn handle(app: &mut app::App, ev: Event) {
    match ev {
        Event::Input(bytes) => app.input(&bytes),
        Event::Core(msg) => app.incoming(msg),
        Event::Probe(_) => {}
    }
}
