//! Talking to herdr-core through `hc connect`.
//!
//! Two child processes: one framed connection (JSON-RPC on channel 0, attach
//! streams on their own channels) and one plain connection that only carries
//! `events.subscribe`. Going through `hc connect` instead of the core's socket
//! keeps us out of platform details (named pipes, elevation checks, macOS
//! sessions) and works the same for every hc install.
//!
//! Frame layout follows herdr-core's `wire.rs` (Apache-2.0):
//! `[channel u32 LE][kind u8][len u32 LE][payload]`.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

pub const DATA: u8 = 0;
pub const CREDIT: u8 = 1;
pub const CLOSE: u8 = 2;
pub const RESIZE: u8 = 3;
pub const FOCUS: u8 = 4;

const HEADER: usize = 9;
const MAX_PAYLOAD: usize = 16 << 20;
const CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// What the connection threads report to the app loop.
pub enum Incoming {
    /// Terminal bytes on an attach channel.
    Stream { channel: u32, data: Vec<u8> },
    /// The core ended an attach channel (reason JSON when it gave one).
    Closed { channel: u32, reason: Option<Value> },
    /// The answer to a `Conn::call_async`. It comes through the same queue as
    /// the stream frames, in the order the core sent them, so an attach's
    /// answer is always seen before the first bytes on its channel.
    Reply {
        id: u64,
        result: std::result::Result<Value, String>,
    },
    /// A notification on the control connection: refresh the list.
    Changed,
    /// A line from the event stream.
    Event(Event),
    /// A connection to the core ended.
    Lost(String),
}

/// One line of `events.subscribe`, as much as the app needs of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// The event's `type` (status, title, created, doc...), or `heartbeat`,
    /// `missed`, `snapshot` (the subscribe answer) and `unknown`.
    pub kind: String,
    /// The terminal it is about (`t7`, or `machine/t7` for another machine's).
    pub terminal: Option<String>,
    pub data: Value,
}

impl Event {
    pub fn parse(line: &str) -> Event {
        let unknown = || Event {
            kind: "unknown".into(),
            terminal: None,
            data: Value::Null,
        };
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return unknown();
        };
        if v.get("result").is_some() || v.get("error").is_some() {
            return Event {
                kind: "snapshot".into(),
                ..unknown()
            };
        }
        let params = &v["params"];
        let kind = match v["method"].as_str() {
            Some("event") => params["type"].as_str().unwrap_or("unknown"),
            Some(other) => other,
            None => "unknown",
        };
        Event {
            kind: kind.to_string(),
            terminal: params["terminal"].as_str().map(str::to_string),
            data: params["data"].clone(),
        }
    }
}

/// Where the `hc` binary is: `HC_TUI_HC`, then `hc` on PATH, then the default
/// Windows install folder.
pub fn hc_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("HC_TUI_HC") {
        return PathBuf::from(p);
    }
    let exe = if cfg!(windows) { "hc.exe" } else { "hc" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if cfg!(windows)
        && let Some(local) = std::env::var_os("LOCALAPPDATA")
    {
        let p = PathBuf::from(local)
            .join("Programs")
            .join("herdr-core")
            .join("hc.exe");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(exe)
}

fn spawn_connect(hc: &PathBuf) -> Result<Child> {
    Command::new(hc)
        .arg("connect")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| {
            format!(
                "cannot start `{} connect` (is herdr-core installed?)",
                hc.display()
            )
        })
}

pub fn encode(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_frame(r: &mut impl Read) -> Option<(u32, u8, Vec<u8>)> {
    let mut header = [0u8; HEADER];
    r.read_exact(&mut header).ok()?;
    let channel = u32::from_le_bytes(header[0..4].try_into().ok()?);
    let len = u32::from_le_bytes(header[5..9].try_into().ok()?) as usize;
    if len > MAX_PAYLOAD {
        return None;
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload).ok()?;
    Some((channel, header[4], payload))
}

/// Who waits for an answer: a blocking `call`, or the app loop (`call_async`).
enum Waiter {
    Blocking(mpsc::Sender<Value>),
    Post,
}

type Pending = Arc<Mutex<HashMap<u64, Waiter>>>;

/// The framed connection: RPC calls plus attach streams.
pub struct Conn {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    pending: Pending,
    next_id: AtomicU64,
    child: Mutex<Option<Child>>,
    /// What the core said in `hello`.
    pub hello: Value,
}

impl Conn {
    pub fn open(hc: &PathBuf, tx: mpsc::Sender<Incoming>) -> Result<Conn> {
        let mut child = spawn_connect(hc)?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let mut reader = BufReader::new(stdout);
        let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "hello", "params": {"framed": true, "generation": 1}});
        stdin.write_all(format!("{hello}\n").as_bytes())?;
        stdin.flush()?;
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .context("no answer from hc connect")?;
        if line.trim().is_empty() {
            bail!(
                "hc connect closed without answering: is the core running? (`hc server start` in a normal, non-admin terminal)"
            );
        }
        let reply: Value = serde_json::from_str(&line).context("hello reply is not JSON")?;
        if let Some(err) = reply.get("error") {
            bail!("hc: {}", describe_error(err));
        }
        let hello = reply["result"].clone();

        let pending: Pending = Arc::default();
        let thread_pending = pending.clone();
        std::thread::spawn(move || {
            while let Some((channel, kind, payload)) = read_frame(&mut reader) {
                match (channel, kind) {
                    (0, DATA) => {
                        let Ok(msg) = serde_json::from_slice::<Value>(&payload) else {
                            continue;
                        };
                        if let Some(id) = msg.get("id").and_then(Value::as_u64)
                            && (msg.get("result").is_some() || msg.get("error").is_some())
                        {
                            let waiter = thread_pending
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .remove(&id);
                            match waiter {
                                Some(Waiter::Blocking(w)) => {
                                    let _ = w.send(msg);
                                }
                                Some(Waiter::Post) => {
                                    let result = match msg.get("error") {
                                        Some(err) => Err(describe_error(err)),
                                        None => Ok(msg["result"].clone()),
                                    };
                                    let _ = tx.send(Incoming::Reply { id, result });
                                }
                                None => {}
                            }
                        } else {
                            let _ = tx.send(Incoming::Changed);
                        }
                    }
                    (ch, DATA) => {
                        let _ = tx.send(Incoming::Stream {
                            channel: ch,
                            data: payload,
                        });
                    }
                    (ch, CLOSE) => {
                        let reason = serde_json::from_slice(&payload).ok();
                        let _ = tx.send(Incoming::Closed {
                            channel: ch,
                            reason,
                        });
                    }
                    _ => {}
                }
            }
            let _ = tx.send(Incoming::Lost("lost the core (control connection)".into()));
        });

        Ok(Conn {
            writer: Arc::new(Mutex::new(Box::new(stdin))),
            pending,
            next_id: AtomicU64::new(1),
            child: Mutex::new(Some(child)),
            hello,
        })
    }

    #[cfg(test)]
    pub fn dummy() -> Conn {
        Conn {
            writer: Arc::new(Mutex::new(Box::new(std::io::sink()))),
            pending: Arc::default(),
            next_id: AtomicU64::new(1),
            child: Mutex::new(None),
            hello: json!({"core": {"name": "this-pc"}}),
        }
    }

    #[cfg(test)]
    pub fn pending_len(&self) -> usize {
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn send(&self, channel: u32, kind: u8, payload: &[u8]) {
        let mut w = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        let _ = w.write_all(&encode(channel, kind, payload));
        let _ = w.flush();
    }

    /// One JSON-RPC call that does not wait: its answer comes to the app loop
    /// as `Incoming::Reply` with the id returned here. The core answers calls
    /// on a framed connection independently, so a slow machine's answer does
    /// not hold up the others.
    pub fn call_async(&self, method: &str, params: Value) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Waiter::Post);
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(0, DATA, req.to_string().as_bytes());
        id
    }

    /// Drops the waiter for a `call_async` we stopped waiting on, so its late
    /// reply is discarded and `pending` does not grow.
    pub fn cancel_async(&self, id: u64) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
    }

    /// One JSON-RPC call; waits for its reply.
    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Waiter::Blocking(tx));
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(0, DATA, req.to_string().as_bytes());
        let reply = rx.recv_timeout(CALL_TIMEOUT).map_err(|_| {
            self.pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
            anyhow!("{method}: no answer from the core")
        })?;
        match reply.get("error") {
            Some(err) => Err(anyhow!("{method}: {}", describe_error(err))),
            None => Ok(reply["result"].clone()),
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Ok(mut c) = self.child.lock()
            && let Some(mut c) = c.take()
        {
            let _ = c.kill();
        }
    }
}

pub fn describe_error(err: &Value) -> String {
    let msg = err["message"].as_str().unwrap_or("error");
    match err["data"]["hint"].as_str() {
        Some(hint) if !hint.is_empty() => format!("{msg} ({hint})"),
        _ => msg.to_string(),
    }
}

/// The plain connection carrying `events.subscribe`: every line after the
/// reply is a notification (an event, a heartbeat every 15 s, or `missed`).
pub struct Events {
    child: Child,
    _stdin: ChildStdin,
}

impl Events {
    pub fn open(hc: &PathBuf, tx: mpsc::Sender<Incoming>) -> Result<Events> {
        let mut child = spawn_connect(hc)?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;
        let req = json!({"jsonrpc": "2.0", "id": 1, "method": "events.subscribe", "params": {}});
        stdin.write_all(format!("{req}\n").as_bytes())?;
        stdin.flush()?;
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let _ = tx.send(Incoming::Event(Event::parse(&line)));
            }
            let _ = tx.send(Incoming::Lost("lost the core (event stream)".into()));
        });
        Ok(Events {
            child,
            _stdin: stdin,
        })
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_read_for_what_they_change() {
        let status = r#"{"jsonrpc":"2.0","method":"event","params":{"data":{"records":{},"reported":true,"status":{"app":"claude-code","state":"done"}},"seq":5324,"terminal":"raspberry/t9","type":"status"}}"#;
        let ev = Event::parse(status);
        assert_eq!(ev.kind, "status");
        assert_eq!(ev.terminal.as_deref(), Some("raspberry/t9"));
        assert_eq!(ev.data["status"]["state"], "done");
        let beat = Event::parse(r#"{"jsonrpc":"2.0","method":"heartbeat","params":{"seq":5303}}"#);
        assert_eq!(beat.kind, "heartbeat");
        assert_eq!(beat.terminal, None);
        let answer = Event::parse(r#"{"id":1,"jsonrpc":"2.0","result":{"seq":1,"terminals":[]}}"#);
        assert_eq!(answer.kind, "snapshot");
        assert_eq!(Event::parse("not json").kind, "unknown");
    }
}
