//! Pure state machine for a continuous live listening session.
//!
//! It turns live speech events into task actions: start a task early from a settled partial or
//! from a final utterance, send later speech to the running task as revisions (never the same
//! one twice per task), start a follow-up task when speech arrives after the task it extended
//! has finished, and stop listening after a quiet spell with no task running. Time is passed
//! in so the machine is deterministic and testable.

use std::time::{Duration, Instant};

/// How long a partial must stay unchanged before it counts as settled.
pub const LIVE_SETTLE: Duration = Duration::from_millis(600);
/// Minimum words in a settled partial before a task starts early.
pub const LIVE_MIN_EARLY_WORDS: usize = 3;
/// Fewest words a finished phrase needs to start a new task.
pub const LIVE_MIN_FINAL_WORDS: usize = 2;
/// Listening ends after this long with no speech and no running task.
pub const LIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Prefix for revisions that restate a still-growing request.
pub const FULL_REQUEST_PREFIX: &str = "Full request so far: ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveAction {
    /// Start a new task with this text.
    StartTask(String),
    /// Send `text` to the running task as a live revision. If it cannot be delivered (the task
    /// has ended or is ending), start a new task with `fallback` instead; never drop it.
    SendUpdate { text: String, fallback: String },
    /// End the listening session.
    StopListening,
}

/// Task text for speech that extends a request whose task already finished.
pub fn follow_up_request(done: &str, full: &str) -> String {
    format!(
        "Earlier request (already done): {done}. The user's full request is: {full}. \
         Do only what has not been done yet; if nothing remains, reply done."
    )
}

#[derive(Debug, Clone)]
pub struct LiveSession {
    /// Current (not yet final) utterance text, whitespace-normalised.
    partial: String,
    partial_changed_at: Instant,
    /// Finalized speech still waiting for the rest of the request.
    pending: String,
    /// Latest text of the current utterance already handed to a task (start text or the last
    /// "full request" revision).
    utterance_acted: Option<String>,
    /// Last revision sent to the current task, for duplicate suppression. Reset whenever a
    /// task starts or ends.
    last_update: Option<String>,
    /// Task state seen on the previous call, to notice task ends.
    task_was_running: bool,
    last_activity: Instant,
    stopped: bool,
}

fn phrase(text: &str) -> String {
    text.trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
        .to_ascii_lowercase()
}

fn unfinished(text: &str) -> bool {
    let lower = phrase(text);
    let request = crate::quick::request(&lower);
    matches!(
        request.split_whitespace().last(),
        Some(
            "a" | "an"
                | "the"
                | "my"
                | "your"
                | "and"
                | "or"
                | "then"
                | "with"
                | "to"
                | "for"
                | "from"
                | "using"
        )
    ) || [
        "want you",
        "need you",
        "like you",
        "can you",
        "could you",
        "would you",
        "want to do is",
        "wanted to do is",
        "what i want is",
        "what i need is",
    ]
    .iter()
    .any(|tail| lower.ends_with(tail))
        || matches!(
            request,
            "i want" | "i need" | "i have" | "i'd like" | "go to" | "open" | "search" | "find"
        )
}

// Only speculate on simple read-only requests. In particular, a pause before
// a qualifier or a negation must never launch an execution command.
fn can_start_early(text: &str) -> bool {
    let lower = phrase(text);
    let request = crate::quick::request(&lower);
    (request.starts_with("read the ") || request.starts_with("check the "))
        && !unfinished(text)
        && !request.split_whitespace().any(|word| {
            matches!(
                word.trim_matches(|c: char| c.is_ascii_punctuation()),
                "and"
                    | "then"
                    | "search"
                    | "send"
                    | "run"
                    | "execute"
                    | "delete"
                    | "deploy"
                    | "stop"
                    | "cancel"
            )
        })
        && crate::intent::plan(text).is_none()
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

impl LiveSession {
    pub fn new(now: Instant) -> Self {
        Self {
            partial: String::new(),
            partial_changed_at: now,
            pending: String::new(),
            utterance_acted: None,
            last_update: None,
            task_was_running: false,
            last_activity: now,
            stopped: false,
        }
    }

    /// Current partial text (for display).
    pub fn partial(&self) -> &str {
        &self.partial
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Call whenever a task is started on this session's behalf (including fallback starts).
    /// Revision dedupe is scoped to one task.
    pub fn task_started(&mut self) {
        self.last_update = None;
        self.task_was_running = true;
    }

    fn observe(&mut self, task_running: bool) {
        if self.task_was_running && !task_running {
            // The task ended: its revision history no longer applies.
            self.last_update = None;
        }
        self.task_was_running = task_running;
    }

    fn start(&mut self, text: String) -> Option<LiveAction> {
        self.task_started();
        Some(LiveAction::StartTask(text))
    }

    /// Records the current utterance's latest partial transcription.
    pub fn on_partial(&mut self, text: &str, now: Instant) {
        self.last_activity = now;
        let text = normalize(text);
        if text.is_empty() || text == self.partial {
            return;
        }
        self.partial = text;
        self.partial_changed_at = now;
    }

    /// Handles a completed utterance and resets the utterance state.
    pub fn on_final(&mut self, text: &str, now: Instant, task_running: bool) -> Option<LiveAction> {
        self.observe(task_running);
        self.last_activity = now;
        let text = normalize(text);
        self.partial.clear();
        if self.stopped || text.is_empty() {
            return None;
        }

        let acted = self.utterance_acted.take();
        let lower = phrase(&text);
        if matches!(
            lower.as_str(),
            "stop" | "cancel" | "never mind" | "nevermind" | "scratch that"
        ) {
            self.pending.clear();
            return if task_running {
                self.update(text.clone(), text)
            } else {
                None
            };
        }

        let pending = std::mem::take(&mut self.pending);
        let text = if pending.is_empty()
            || lower
                .strip_prefix(&phrase(&pending))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
            || matches!(
                lower.split_whitespace().next(),
                Some("actually" | "actually," | "instead" | "no" | "no,")
            ) {
            text
        } else {
            format!("{pending} {text}")
        };
        if unfinished(&text) {
            self.pending = text.trim_end_matches(['.', ',', '?', '!']).to_string();
            self.utterance_acted = acted;
            return None;
        }

        match acted {
            // This utterance already started or revised a task.
            Some(prev) if text == prev => None,
            Some(prev) if task_running => {
                let fallback = follow_up_request(&prev, &text);
                self.update(format!("{FULL_REQUEST_PREFIX}{text}"), fallback)
            }
            // The task it extended has finished: do the rest as a follow-up task.
            Some(prev) => self.start(follow_up_request(&prev, &text)),
            None if task_running => self.update(text.clone(), text),
            // A lone word is usually noise or filler ("okay", a cough); never start a task on it.
            None if word_count(&text) < LIVE_MIN_FINAL_WORDS => None,
            None => self.start(text),
        }
    }

    /// Periodic check: early start from a settled partial, growth revisions, and idle stop.
    pub fn tick(&mut self, now: Instant, task_running: bool) -> Option<LiveAction> {
        if self.stopped {
            return None;
        }
        self.observe(task_running);
        if task_running {
            self.last_activity = now;
        }

        let settled = !self.partial.is_empty()
            && now.saturating_duration_since(self.partial_changed_at) >= LIVE_SETTLE;
        if settled
            && self.pending.is_empty()
            && (!task_running || self.utterance_acted.is_some())
            && can_start_early(&self.partial)
        {
            match self.utterance_acted.clone() {
                None if !task_running && word_count(&self.partial) >= LIVE_MIN_EARLY_WORDS => {
                    self.utterance_acted = Some(self.partial.clone());
                    return self.start(self.partial.clone());
                }
                Some(prev) if task_running && prev != self.partial => {
                    let full = self.partial.clone();
                    self.utterance_acted = Some(full.clone());
                    let fallback = follow_up_request(&prev, &full);
                    if let Some(action) =
                        self.update(format!("{FULL_REQUEST_PREFIX}{full}"), fallback)
                    {
                        return Some(action);
                    }
                }
                _ => {}
            }
        }

        if !task_running && now.saturating_duration_since(self.last_activity) >= LIVE_IDLE_TIMEOUT {
            self.stopped = true;
            return Some(LiveAction::StopListening);
        }
        None
    }

    fn update(&mut self, text: String, fallback: String) -> Option<LiveAction> {
        if self.last_update.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.last_update = Some(text.clone());
        Some(LiveAction::SendUpdate { text, fallback })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn upd(text: &str, fallback: &str) -> Option<LiveAction> {
        Some(LiveAction::SendUpdate {
            text: text.into(),
            fallback: fallback.into(),
        })
    }

    #[test]
    fn settled_partial_with_three_words_starts_task_after_600ms() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        s.on_partial("open safari", t0);
        assert_eq!(s.tick(t0 + ms(700), false), None, "two words never start early");

        s.on_partial("check the weather", t0 + ms(800));
        assert_eq!(s.tick(t0 + ms(1300), false), None, "not settled yet");
        assert_eq!(
            s.tick(t0 + ms(1400), false),
            Some(LiveAction::StartTask("check the weather".into()))
        );
        // Same utterance never starts twice.
        assert_eq!(s.tick(t0 + ms(2500), true), None);
    }

    #[test]
    fn changing_partial_resets_settle_timer() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        s.on_partial("read the mail", t0);
        s.on_partial("read the mail draft", t0 + ms(500));
        assert_eq!(s.tick(t0 + ms(800), false), None);
        assert_eq!(
            s.tick(t0 + ms(1100), false),
            Some(LiveAction::StartTask("read the mail draft".into()))
        );
    }

    #[test]
    fn first_final_starts_task_even_when_short() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        s.on_partial("open", t0);
        assert_eq!(
            s.on_final(" open  Notes ", t0 + ms(200), false),
            Some(LiveAction::StartTask("open Notes".into()))
        );
        assert_eq!(s.partial(), "");
    }

    #[test]
    fn growth_after_start_sends_full_request_once_with_follow_up_fallback() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        s.on_partial("check the weather", t0);
        assert!(matches!(s.tick(t0 + ms(600), false), Some(LiveAction::StartTask(_))));

        s.on_partial("check the weather in Tokyo", t0 + ms(900));
        assert_eq!(s.tick(t0 + ms(1200), true), None, "not settled");
        assert_eq!(
            s.tick(t0 + ms(1500), true),
            upd(
                "Full request so far: check the weather in Tokyo",
                &follow_up_request("check the weather", "check the weather in Tokyo"),
            )
        );
        // Settled text unchanged: nothing more.
        assert_eq!(s.tick(t0 + ms(2500), true), None);
        // Final equal to the last sent text is a duplicate.
        assert_eq!(
            s.on_final("check the weather in Tokyo", t0 + ms(2600), true),
            None
        );
    }

    #[test]
    fn growth_final_is_sent_when_it_differs() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        s.on_partial("read the mail", t0);
        assert!(matches!(s.tick(t0 + ms(600), false), Some(LiveAction::StartTask(_))));
        s.on_partial("read the mail from Sam", t0 + ms(700));
        assert_eq!(
            s.on_final("read the mail from Sam", t0 + ms(900), true),
            upd(
                "Full request so far: read the mail from Sam",
                &follow_up_request("read the mail", "read the mail from Sam"),
            )
        );
        // Final equal to the start text sends nothing.
        let mut s2 = LiveSession::new(t0);
        s2.on_partial("read the first note", t0);
        assert!(matches!(s2.tick(t0 + ms(600), false), Some(LiveAction::StartTask(_))));
        assert_eq!(s2.on_final("read the first note", t0 + ms(800), true), None);
    }

    #[test]
    fn changed_final_after_early_task_finished_starts_follow_up() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        s.on_partial("check the weather", t0);
        assert!(matches!(s.tick(t0 + ms(600), false), Some(LiveAction::StartTask(_))));
        assert_eq!(s.tick(t0 + ms(700), true), None);
        // The task finished before the user stopped talking.
        assert_eq!(
            s.on_final("check the weather in Tokyo", t0 + ms(2000), false),
            Some(LiveAction::StartTask(follow_up_request(
                "check the weather",
                "check the weather in Tokyo"
            )))
        );
        assert!(follow_up_request("a", "a b").starts_with("Earlier request (already done): a."));
        assert!(follow_up_request("a", "a b")
            .ends_with("Do only what has not been done yet; if nothing remains, reply done."));

        // An unchanged repeat after the task finished is still suppressed.
        let mut s2 = LiveSession::new(t0);
        s2.on_partial("read the first note", t0);
        assert!(matches!(s2.tick(t0 + ms(600), false), Some(LiveAction::StartTask(_))));
        assert_eq!(s2.on_final("read the first note", t0 + ms(2000), false), None);
    }

    #[test]
    fn new_utterance_final_during_task_is_sent_as_is_and_deduped() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        assert!(matches!(
            s.on_final("open safari", t0, false),
            Some(LiveAction::StartTask(_))
        ));

        // A new utterance while the task runs: partials never act early.
        s.on_partial("actually use chrome", t0 + ms(100));
        assert_eq!(s.tick(t0 + ms(1000), true), None);
        assert_eq!(
            s.on_final("actually use chrome", t0 + ms(1100), true),
            upd("actually use chrome", "actually use chrome")
        );
        // Saying exactly the same thing again in the same task is not resent.
        assert_eq!(s.on_final("actually use chrome", t0 + ms(2000), true), None);
        // Something different is.
        assert_eq!(s.on_final("stop", t0 + ms(3000), true), upd("stop", "stop"));
    }

    #[test]
    fn dedupe_is_scoped_to_one_task() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        assert!(matches!(s.on_final("open safari", t0, false), Some(LiveAction::StartTask(_))));
        assert_eq!(s.on_final("scroll down", t0 + ms(500), true), upd("scroll down", "scroll down"));

        // Task ends (seen by a tick), a new task starts, the same words count again.
        assert_eq!(s.tick(t0 + ms(1000), false), None);
        assert!(matches!(s.on_final("open mail", t0 + ms(1500), false), Some(LiveAction::StartTask(_))));
        assert_eq!(s.on_final("scroll down", t0 + ms(2000), true), upd("scroll down", "scroll down"));

        // A start reported by the driver (fallback start) also resets it.
        s.task_started();
        assert_eq!(s.on_final("scroll down", t0 + ms(2500), true), upd("scroll down", "scroll down"));
    }

    #[test]
    fn undeliverable_update_carries_fresh_final_fallback() {
        // The driver starts `fallback` when delivery fails; for a new utterance that is the
        // plain Final, exactly as if no task had been running.
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        assert!(matches!(s.on_final("open safari", t0, false), Some(LiveAction::StartTask(_))));
        match s.on_final("now open mail", t0 + ms(500), true) {
            Some(LiveAction::SendUpdate { fallback, .. }) => assert_eq!(fallback, "now open mail"),
            other => panic!("expected update, got {other:?}"),
        }
    }

    #[test]
    fn final_with_no_task_running_starts_a_new_task() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        assert!(matches!(
            s.on_final("open safari", t0, false),
            Some(LiveAction::StartTask(_))
        ));
        assert_eq!(
            s.on_final("now open mail", t0 + ms(5000), false),
            Some(LiveAction::StartTask("now open mail".into()))
        );
        assert_eq!(s.on_final("   ", t0 + ms(6000), false), None);
    }

    #[test]
    fn stops_after_30s_idle_without_task() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        assert_eq!(s.tick(t0 + Duration::from_secs(29), false), None);
        assert_eq!(
            s.tick(t0 + Duration::from_secs(30), false),
            Some(LiveAction::StopListening)
        );
        assert!(s.is_stopped());
        assert_eq!(s.tick(t0 + Duration::from_secs(31), false), None);
    }

    #[test]
    fn running_task_and_speech_keep_session_alive() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        // A running task keeps the session open however long it takes.
        assert_eq!(s.tick(t0 + Duration::from_secs(60), true), None);
        // The 30 s count starts when the task ends.
        assert_eq!(s.tick(t0 + Duration::from_secs(80), false), None);
        // Speech resets the idle timer.
        s.on_partial("hmm", t0 + Duration::from_secs(85));
        assert_eq!(s.tick(t0 + Duration::from_secs(110), false), None);
        assert_eq!(
            s.tick(t0 + Duration::from_secs(115), false),
            Some(LiveAction::StopListening)
        );
    }
    #[test]
    fn single_word_final_does_not_start_a_task() {
        let t0 = Instant::now();
        let mut s = LiveSession::new(t0);
        assert_eq!(s.on_final("Skirt", t0, false), None);
        assert!(matches!(s.on_final("Open Spotify", t0, false), Some(LiveAction::StartTask(_))));
    }

}

#[cfg(test)]
#[path = "../../tests/live_flow.rs"]
mod live_flow;
