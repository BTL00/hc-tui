//! Fetching the model without waiting for it.
//!
//! The terminal list and each machine's layout are asked for with
//! `Conn::call_async`, so drawing and typing never wait on a machine. A `Feed`
//! is one such question: at most one call of it is out at a time, changes that
//! arrive meanwhile are gathered into the next call, and after a slow answer
//! it pauses before asking again, so a slow link is not kept busy with us.
//!
//! The core's `terminal.list` waits about 3 s for each connected machine and
//! then answers without that machine's terminals (it still calls it
//! connected). `merge_list` keeps what such a machine had, and the machine is
//! shown as stale until it answers again.

use crate::app::Term;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Changes arriving close together go into one call.
pub const DEBOUNCE: Duration = Duration::from_millis(120);
/// An answer slower than this marks its machine slow.
pub const SLOW: Duration = Duration::from_millis(1500);
/// A list this slow that has none of a connected machine's terminals means the
/// core stopped waiting for that machine (it waits about 3 s).
pub const LIST_CUT: Duration = Duration::from_millis(2500);
/// A layout call out this long marks its machine stale.
pub const STALE_WAIT: Duration = Duration::from_secs(5);
/// A call unanswered for this long is given up; its late answer is ignored.
pub const GIVE_UP: Duration = Duration::from_secs(30);
/// The longest pause after a slow answer before asking again.
pub const MAX_GAP: Duration = Duration::from_secs(5);

/// One question asked of the core again and again.
#[derive(Debug, Default)]
pub struct Feed {
    /// Asking is wanted at or after this moment.
    due: Option<Instant>,
    /// The call out now: its id and when it went.
    inflight: Option<(u64, Instant)>,
    /// How long the last answer took.
    pub took: Option<Duration>,
    /// When the last answer came.
    answered_at: Option<Instant>,
    /// When it last brought good data.
    pub fresh: Option<Instant>,
    /// What went wrong with the last call, if it did.
    pub error: Option<String>,
}

impl Feed {
    /// Asks for a call `delay` from now (or sooner if one is already due).
    pub fn want(&mut self, now: Instant, delay: Duration) {
        let at = now + delay;
        if self.due.is_none_or(|d| d > at) {
            self.due = Some(at);
        }
    }

    /// After a slow answer, not again before a pause as long as it took.
    fn earliest(&self) -> Option<Instant> {
        let (Some(at), Some(took)) = (self.answered_at, self.took) else {
            return None;
        };
        (took >= SLOW).then(|| at + took.min(MAX_GAP))
    }

    fn next_at(&self) -> Option<Instant> {
        let due = self.due?;
        Some(self.earliest().map_or(due, |e| e.max(due)))
    }

    /// If the call out now has waited for `GIVE_UP`, abandons it and returns
    /// its id (so the caller can drop its waiter), scheduling a retry after
    /// the slow-answer pause.
    pub fn give_up(&mut self, now: Instant) -> Option<u64> {
        let (id, at) = self.inflight?;
        if now.duration_since(at) < GIVE_UP {
            return None;
        }
        self.inflight = None;
        self.error = Some("no answer".into());
        self.took = Some(now.duration_since(at));
        self.answered_at = Some(now);
        self.due.get_or_insert(now);
        Some(id)
    }

    /// Whether to send the call now (then say `sent`). Gives up on a call
    /// that has been out for `GIVE_UP`, and asks again.
    pub fn ready(&mut self, now: Instant) -> bool {
        let _ = self.give_up(now);
        if self.inflight.is_some() {
            return false;
        }
        self.next_at().is_some_and(|at| now >= at)
    }

    pub fn sent(&mut self, id: u64, now: Instant) {
        self.inflight = Some((id, now));
        self.due = None;
    }

    /// When the call out now went, if one is out.
    pub fn sent_at(&self) -> Option<Instant> {
        self.inflight.map(|(_, at)| at)
    }

    /// Records the answer to call `id`. False when it is not this feed's call
    /// (or came after it was given up): then it should be ignored.
    pub fn answered(&mut self, id: u64, now: Instant, error: Option<String>) -> bool {
        match self.inflight {
            Some((want, at)) if want == id => {
                self.inflight = None;
                self.took = Some(now.duration_since(at));
                self.answered_at = Some(now);
                if error.is_none() {
                    self.fresh = Some(now);
                }
                self.error = error;
                true
            }
            _ => false,
        }
    }

    /// How long the call out now has been waiting.
    pub fn waiting(&self, now: Instant) -> Option<Duration> {
        self.inflight.map(|(_, at)| now.duration_since(at))
    }

    /// Answered at least once, and nothing out or wanted now.
    pub fn settled(&self) -> bool {
        self.answered_at.is_some() && self.inflight.is_none() && self.due.is_none()
    }

    /// The next moment `ready` might turn true, for the main loop's wait.
    pub fn wake(&self) -> Option<Instant> {
        match self.inflight {
            Some((_, at)) => Some(at + GIVE_UP),
            None => self.next_at(),
        }
    }
}

/// How a machine's answers are coming, as the sidebar shows it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Health {
    Ok,
    /// It answers, slowly: how long its last answer took.
    Slow(Duration),
    /// It did not answer the last time it was asked: what is shown is from
    /// this long ago.
    Stale(Duration),
}

impl Health {
    /// The sidebar's word for it; None when all is well.
    pub fn note(&self) -> Option<String> {
        match self {
            Health::Ok => None,
            Health::Slow(t) => Some(format!("slow {:.1}s", t.as_secs_f32())),
            Health::Stale(age) => Some(format!("stale {}", short_age(*age))),
        }
    }
}

fn short_age(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        _ => format!("{}h", s / 3600),
    }
}

/// A new terminal list merged with what was known. `took` is how long the
/// list call took; `connected` the machines the list calls connected and
/// `connecting` the ones reconnecting (the list has none of theirs; what
/// they had stays). Returns the terminals to show and the connected
/// machines that were cut off (their terminals are the old ones).
pub fn merge_list(
    old: &[Term],
    mut new: Vec<Term>,
    connected: &[String],
    connecting: &[String],
    took: Duration,
) -> (Vec<Term>, Vec<String>) {
    let mut cut = Vec::new();
    let mut keep: Vec<&String> = connecting.iter().collect();
    for m in connected {
        let answered = new.iter().any(|t| t.on.as_deref() == Some(m));
        let had = old.iter().any(|t| t.on.as_deref() == Some(m));
        if !answered && had && took >= LIST_CUT {
            keep.push(m);
            cut.push(m.clone());
        }
    }
    for m in keep {
        if new.iter().any(|t| t.on.as_deref() == Some(m.as_str())) {
            continue;
        }
        new.extend(
            old.iter()
                .filter(|t| t.on.as_deref() == Some(m.as_str()))
                .cloned(),
        );
    }
    (new, cut)
}

/// When events last changed a terminal's facts (per field, so a title event
/// does not overwrite a newer status from `terminal.list`, or vice versa).
#[derive(Clone, Copy, Debug, Default)]
pub struct Patched {
    pub status: Option<Instant>,
    pub title: Option<Instant>,
}

impl Patched {
    pub fn any_after(&self, sent: Instant) -> bool {
        self.status.is_some_and(|at| at > sent) || self.title.is_some_and(|at| at > sent)
    }
}

/// Terminal facts changed by events after a list call went out are newer than
/// that list's: keep them. `patched` says when each field was last patched.
pub fn keep_patched(
    terms: &mut [Term],
    old: &[Term],
    patched: &HashMap<String, Patched>,
    sent: Instant,
) {
    for t in terms.iter_mut() {
        let Some(p) = patched.get(&t.address) else {
            continue;
        };
        let keep_status = p.status.is_some_and(|at| at > sent);
        let keep_title = p.title.is_some_and(|at| at > sent);
        if (keep_status || keep_title)
            && let Some(o) = old.iter().find(|o| o.address == t.address)
        {
            if keep_status {
                t.status = o.status.clone();
                t.app = o.app.clone();
            }
            if keep_title {
                t.title = o.title.clone();
            }
        }
    }
}

/// Terminals spawned after a list call went out are not in that list yet:
/// keep them until a newer list arrives.
pub fn keep_spawned(
    terms: &mut Vec<Term>,
    old: &[Term],
    spawned: &HashMap<String, Instant>,
    sent: Instant,
) {
    for (address, &at) in spawned {
        if at > sent
            && !terms.iter().any(|t| &t.address == address)
            && let Some(o) = old.iter().find(|o| &o.address == address)
        {
            terms.push(o.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(address: &str, status: &str) -> Term {
        Term {
            address: address.into(),
            on: address.split_once('/').map(|(m, _)| m.to_string()),
            name: None,
            title: String::new(),
            cwd: String::new(),
            status: status.into(),
            app: String::new(),
            live: true,
            ephemeral: false,
        }
    }

    #[test]
    fn one_call_at_a_time_and_changes_gathered() {
        let t0 = Instant::now();
        let mut f = Feed::default();
        f.want(t0, DEBOUNCE);
        assert!(!f.ready(t0));
        assert!(f.ready(t0 + DEBOUNCE));
        f.sent(1, t0 + DEBOUNCE);
        // Wanted again while out: not before the answer.
        f.want(t0 + DEBOUNCE, Duration::ZERO);
        assert!(!f.ready(t0 + Duration::from_secs(1)));
        assert!(f.answered(1, t0 + Duration::from_millis(200), None));
        assert!(f.ready(t0 + Duration::from_millis(200)));
    }

    #[test]
    fn pauses_after_a_slow_answer() {
        let t0 = Instant::now();
        let mut f = Feed::default();
        f.want(t0, Duration::ZERO);
        assert!(f.ready(t0));
        f.sent(1, t0);
        let back = t0 + Duration::from_secs(3);
        f.want(t0, Duration::ZERO);
        assert!(f.answered(1, back, None));
        assert!(!f.ready(back + Duration::from_secs(2)));
        assert!(f.ready(back + Duration::from_secs(3)));
        assert_eq!(f.wake(), Some(back + Duration::from_secs(3)));
    }

    #[test]
    fn gives_up_and_ignores_the_late_answer() {
        let t0 = Instant::now();
        let mut f = Feed::default();
        f.want(t0, Duration::ZERO);
        assert!(f.ready(t0));
        f.sent(7, t0);
        assert!(!f.ready(t0 + Duration::from_secs(29)));
        let later = t0 + GIVE_UP;
        // Gave up: the pause after a slow answer still applies.
        assert!(!f.ready(later));
        assert_eq!(f.error.as_deref(), Some("no answer"));
        assert!(f.ready(later + MAX_GAP));
        f.sent(8, later + MAX_GAP);
        assert!(!f.answered(7, later + MAX_GAP, None));
        assert!(f.answered(8, later + MAX_GAP + DEBOUNCE, None));
    }

    #[test]
    fn errors_keep_the_last_fresh_moment() {
        let t0 = Instant::now();
        let mut f = Feed::default();
        f.want(t0, Duration::ZERO);
        f.ready(t0);
        f.sent(1, t0);
        f.answered(1, t0, None);
        assert_eq!(f.fresh, Some(t0));
        f.want(t0, Duration::ZERO);
        f.ready(t0);
        f.sent(2, t0);
        f.answered(2, t0 + Duration::from_millis(5), Some("unavailable".into()));
        assert_eq!(f.fresh, Some(t0));
        assert_eq!(f.error.as_deref(), Some("unavailable"));
        assert!(f.settled());
    }

    #[test]
    fn a_cut_machine_keeps_its_terminals() {
        let old = vec![term("t1", "idle"), term("pi/t9", "working")];
        let new = vec![term("t1", "done")];
        let connected = vec!["pi".to_string()];
        let (terms, cut) = merge_list(&old, new.clone(), &connected, &[], Duration::from_secs(3));
        assert_eq!(cut, vec!["pi".to_string()]);
        assert_eq!(terms.len(), 2);
        assert_eq!(terms[0].status, "done");
        assert_eq!(terms[1].address, "pi/t9");
        // Quick and empty: it really has no terminals now.
        let (terms, cut) = merge_list(&old, new, &connected, &[], Duration::from_millis(80));
        assert!(cut.is_empty());
        assert_eq!(terms.len(), 1);
    }

    #[test]
    fn a_machine_that_answered_is_not_cut() {
        let old = vec![term("pi/t9", "working")];
        let new = vec![term("pi/t9", "done"), term("pi/ta", "idle")];
        let (terms, cut) = merge_list(&old, new, &["pi".into()], &[], Duration::from_secs(3));
        assert!(cut.is_empty());
        assert_eq!(terms.len(), 2);
        assert_eq!(terms[0].status, "done");
    }

    #[test]
    fn a_reconnecting_machine_keeps_its_terminals() {
        let old = vec![term("t1", "idle"), term("pi/t9", "working")];
        let new = vec![term("t1", "idle")];
        let (terms, cut) = merge_list(
            &old,
            new,
            &[],
            &["pi".to_string()],
            Duration::from_millis(40),
        );
        assert!(cut.is_empty());
        assert_eq!(terms.len(), 2);
        assert_eq!(terms[1].address, "pi/t9");
    }

    #[test]
    fn empty_healthy_machine_is_not_marked_cut_when_another_is_slow() {
        let old = vec![term("t1", "idle"), term("pi/t9", "working")];
        let new = vec![term("t1", "done")];
        let connected = vec!["pi".to_string(), "vps".to_string()];
        let (terms, cut) = merge_list(&old, new, &connected, &[], Duration::from_secs(3));
        assert_eq!(cut, vec!["pi".to_string()]);
        assert_eq!(terms.len(), 2);
    }

    #[test]
    fn newer_event_facts_win_over_an_older_list_per_field() {
        let t0 = Instant::now();
        let mut old_t1 = term("t1", "done");
        old_t1.title = "old title".into();
        let old = vec![old_t1];
        let mut new_t1 = term("t1", "working");
        new_t1.title = "new title".into();
        let mut new = vec![new_t1, term("t2", "idle")];
        let mut patched = HashMap::new();
        patched.insert(
            "t1".to_string(),
            Patched {
                status: Some(t0 + Duration::from_millis(50)),
                title: None,
            },
        );
        keep_patched(&mut new, &old, &patched, t0);
        // Status came from the newer event; title was not patched so the list's newer title survives.
        assert_eq!(new[0].status, "done");
        assert_eq!(new[0].title, "new title");
        // A list asked for after the event has the newer facts itself.
        let mut new = vec![term("t1", "idle")];
        keep_patched(&mut new, &old, &patched, t0 + Duration::from_millis(60));
        assert_eq!(new[0].status, "idle");
    }

    #[test]
    fn recently_spawned_terminal_survives_an_older_list() {
        let t0 = Instant::now();
        let old = vec![term("t1", "idle"), term("pi/t2", "idle")];
        let mut new = vec![term("t1", "working")];
        let mut spawned = HashMap::new();
        spawned.insert("pi/t2".to_string(), t0 + Duration::from_millis(50));
        keep_spawned(&mut new, &old, &spawned, t0);
        assert_eq!(new.len(), 2);
        assert_eq!(new[1].address, "pi/t2");
        // Once a list asked for after the spawn returns without it, it is not re-added.
        let mut newer = vec![term("t1", "working")];
        keep_spawned(&mut newer, &old, &spawned, t0 + Duration::from_millis(60));
        assert_eq!(newer.len(), 1);
    }

    #[test]
    fn health_words() {
        assert_eq!(Health::Ok.note(), None);
        assert_eq!(
            Health::Slow(Duration::from_millis(3140)).note().as_deref(),
            Some("slow 3.1s")
        );
        assert_eq!(
            Health::Stale(Duration::from_secs(75)).note().as_deref(),
            Some("stale 1m")
        );
    }
}
