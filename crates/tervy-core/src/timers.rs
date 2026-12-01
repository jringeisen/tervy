//! Timers that type a message into a session later: once after a delay,
//! once the agent is next idle, or repeatedly. Pure scheduling; the
//! supervisor decides what "idle" means, writes the text, and drops timers
//! whose session is gone. Timers live in memory and end when Tervy quits.
use crate::supervisor::SessionId;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const MAX_MESSAGE: usize = 4 * 1024;
pub const MAX_DELAY_MINUTES: u64 = 24 * 60;
/// Repeats are at least this far apart, so a loop cannot flood an agent.
pub const MIN_REPEAT_MINUTES: u64 = 5;
pub const MAX_PER_SESSION: usize = 10;
pub const MAX_TOTAL: usize = 50;
/// How often a due "when idle" timer rechecks a busy agent.
pub const IDLE_RECHECK: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub message: String,
    /// Minutes before the first send (0: now, or the next idle moment).
    pub delay_minutes: u64,
    /// Hold a due send until the agent is idle.
    pub when_idle: bool,
    /// Repeat this many minutes after each send.
    pub every_minutes: Option<u64>,
}

impl Request {
    pub fn validate(&self) -> Result<(), String> {
        let message = self.message.trim();
        if message.is_empty() || message.len() > MAX_MESSAGE {
            return Err("Timer message must be 1 byte to 4 KiB".into());
        }
        // Control bytes would act as keys (Ctrl-C, Ctrl-D, Return, escapes).
        if message
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            return Err("Timer message may contain only text, newlines and tabs".into());
        }
        if self.delay_minutes > MAX_DELAY_MINUTES {
            return Err("Timers can wait at most 24 hours".into());
        }
        if self
            .every_minutes
            .is_some_and(|every| !(MIN_REPEAT_MINUTES..=MAX_DELAY_MINUTES).contains(&every))
        {
            return Err(format!(
                "Repeat every {MIN_REPEAT_MINUTES} minutes to 24 hours"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timer {
    pub id: u64,
    pub session: SessionId,
    /// "You", or the agent that set it on itself.
    pub created_by: String,
    pub request: Request,
    /// Monotonic time of the next send.
    pub due: Duration,
    /// Due, but waiting for the agent to be idle.
    pub waiting: bool,
    pub sent: u32,
}

/// Whether a due timer may be sent to its session now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    /// Idle agent, or a session that does not report a state.
    Idle,
    /// Busy agent: plain timers may type (agents queue input); "when idle"
    /// timers wait.
    Busy,
    /// The agent is asking for approval or attention: a typed Return could
    /// answer it, so every timer waits.
    Blocked,
}

/// A timer whose message should be typed now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fire {
    pub timer: u64,
    pub session: SessionId,
    pub message: String,
    pub created_by: String,
    /// The timer stays scheduled (it repeats).
    pub repeats: bool,
}

#[derive(Default)]
pub struct Timers {
    timers: Vec<Timer>,
    next_id: u64,
}

impl Timers {
    pub fn add(
        &mut self,
        session: SessionId,
        created_by: &str,
        request: Request,
        now: Duration,
    ) -> Result<Timer, String> {
        request.validate()?;
        if self.timers.len() >= MAX_TOTAL {
            return Err(format!("At most {MAX_TOTAL} timers can be set"));
        }
        if self.for_session(session).len() >= MAX_PER_SESSION {
            return Err(format!(
                "A session can have at most {MAX_PER_SESSION} timers"
            ));
        }
        self.next_id += 1;
        let timer = Timer {
            id: self.next_id,
            session,
            created_by: created_by
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect(),
            due: now + Duration::from_secs(request.delay_minutes * 60),
            request: Request {
                message: request.message.trim().to_owned(),
                ..request
            },
            waiting: false,
            sent: 0,
        };
        self.timers.push(timer.clone());
        Ok(timer)
    }

    pub fn cancel(&mut self, id: u64) -> Option<Timer> {
        let index = self.timers.iter().position(|timer| timer.id == id)?;
        Some(self.timers.remove(index))
    }

    /// Drop every timer of a session (closed, removed or exited).
    pub fn drop_session(&mut self, session: SessionId) -> Vec<Timer> {
        let (gone, kept) = std::mem::take(&mut self.timers)
            .into_iter()
            .partition(|timer| timer.session == session);
        self.timers = kept;
        gone
    }

    pub fn all(&self) -> &[Timer] {
        &self.timers
    }

    pub fn for_session(&self, session: SessionId) -> Vec<&Timer> {
        self.timers
            .iter()
            .filter(|t| t.session == session)
            .collect()
    }

    pub fn next_due(&self) -> Option<Duration> {
        self.timers.iter().map(|timer| timer.due).min()
    }

    /// Timers due at `now`. A timer whose session is blocked, or busy while
    /// it waits for idle, is held and rechecked shortly. Sent repeating
    /// timers are rescheduled; sent one-shot timers are removed.
    pub fn take_due(
        &mut self,
        now: Duration,
        readiness: impl Fn(SessionId) -> Readiness,
    ) -> Vec<Fire> {
        let mut fires = Vec::new();
        for timer in &mut self.timers {
            if timer.due > now {
                continue;
            }
            let hold = match readiness(timer.session) {
                Readiness::Idle => false,
                Readiness::Busy => timer.request.when_idle,
                Readiness::Blocked => true,
            };
            if hold {
                timer.waiting = true;
                timer.due = now + IDLE_RECHECK;
                continue;
            }
            timer.waiting = false;
            timer.sent += 1;
            let repeats = timer.request.every_minutes.is_some();
            fires.push(Fire {
                timer: timer.id,
                session: timer.session,
                message: timer.request.message.clone(),
                created_by: timer.created_by.clone(),
                repeats,
            });
            if let Some(every) = timer.request.every_minutes {
                timer.due = now + Duration::from_secs(every * 60);
            }
        }
        let fired: Vec<u64> = fires
            .iter()
            .filter(|fire| !fire.repeats)
            .map(|fire| fire.timer)
            .collect();
        self.timers.retain(|timer| !fired.contains(&timer.id));
        fires
    }
}

/// Short description for lists and notices: "in 10 min", "every 30 min", …
pub fn describe(timer: &Timer, now: Duration) -> String {
    let minutes = timer.due.saturating_sub(now).as_secs().div_ceil(60);
    let mut text = if timer.waiting {
        "waiting for the agent".to_string()
    } else if minutes == 0 {
        "now".to_string()
    } else {
        format!("in {minutes} min")
    };
    if timer.request.when_idle && !timer.waiting {
        text.push_str(", when idle");
    }
    if let Some(every) = timer.request.every_minutes {
        text.push_str(&format!(", then every {every} min"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(delay: u64, when_idle: bool, every: Option<u64>) -> Request {
        Request {
            message: " check CI ".into(),
            delay_minutes: delay,
            when_idle,
            every_minutes: every,
        }
    }
    fn mins(n: u64) -> Duration {
        Duration::from_secs(n * 60)
    }

    #[test]
    fn requests_validate() {
        assert!(request(10, false, None).validate().is_ok());
        assert!(request(24 * 60 + 1, false, None).validate().is_err());
        assert!(
            request(0, false, Some(1)).validate().is_err(),
            "repeats at least 5 min apart"
        );
        assert!(
            Request {
                message: "\x1b[2J".into(),
                ..request(0, false, None)
            }
            .validate()
            .is_err()
        );
        assert!(
            Request {
                message: "  ".into(),
                ..request(0, false, None)
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn one_shot_fires_once_and_is_removed() {
        let mut timers = Timers::default();
        let timer = timers
            .add(SessionId(1), "You", request(10, false, None), mins(0))
            .unwrap();
        assert_eq!(timer.request.message, "check CI");
        assert_eq!(timers.next_due(), Some(mins(10)));
        assert!(timers.take_due(mins(9), |_| Readiness::Idle).is_empty());
        let fired = timers.take_due(mins(10), |_| Readiness::Idle);
        assert_eq!(fired.len(), 1);
        assert!(!fired[0].repeats);
        assert!(timers.all().is_empty());
    }

    #[test]
    fn when_idle_waits_and_repeats_reschedule() {
        let mut timers = Timers::default();
        timers
            .add(SessionId(1), "Claude", request(0, true, Some(30)), mins(0))
            .unwrap();
        // Busy agent: held and rechecked soon.
        assert!(timers.take_due(mins(0), |_| Readiness::Busy).is_empty());
        assert!(timers.all()[0].waiting);
        assert_eq!(
            describe(&timers.all()[0], mins(0)),
            "waiting for the agent, then every 30 min"
        );
        assert_eq!(timers.next_due(), Some(IDLE_RECHECK));
        let fired = timers.take_due(IDLE_RECHECK, |_| Readiness::Idle);
        assert_eq!(fired.len(), 1);
        assert!(fired[0].repeats);
        assert_eq!(timers.all()[0].due, IDLE_RECHECK + mins(30));
        assert_eq!(timers.all()[0].sent, 1);
        assert_eq!(
            describe(&timers.all()[0], IDLE_RECHECK),
            "in 30 min, when idle, then every 30 min"
        );
    }

    #[test]
    fn limits_cancel_and_session_drop() {
        let mut timers = Timers::default();
        for _ in 0..MAX_PER_SESSION {
            timers
                .add(SessionId(1), "You", request(5, false, None), mins(0))
                .unwrap();
        }
        assert!(
            timers
                .add(SessionId(1), "You", request(5, false, None), mins(0))
                .is_err()
        );
        let other = timers
            .add(SessionId(2), "You", request(5, false, None), mins(0))
            .unwrap();
        assert_eq!(timers.cancel(other.id).map(|t| t.id), Some(other.id));
        assert!(timers.cancel(other.id).is_none());
        assert_eq!(timers.drop_session(SessionId(1)).len(), MAX_PER_SESSION);
        assert!(timers.all().is_empty());
    }

    #[test]
    fn control_bytes_are_refused_but_newlines_and_tabs_allowed() {
        for bad in ["stop\u{3}", "x\u{4}", "a\rb", "\x1b[2J"] {
            assert!(
                Request {
                    message: bad.into(),
                    ..request(0, false, None)
                }
                .validate()
                .is_err(),
                "{bad:?}"
            );
        }
        assert!(
            Request {
                message: "two\nlines\tok".into(),
                ..request(0, false, None)
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn approval_prompts_hold_every_timer_and_busy_holds_only_when_idle_ones() {
        let mut timers = Timers::default();
        timers
            .add(SessionId(1), "You", request(0, false, None), mins(0))
            .unwrap();
        timers
            .add(SessionId(1), "You", request(0, true, None), mins(0))
            .unwrap();
        assert!(
            timers.take_due(mins(0), |_| Readiness::Blocked).is_empty(),
            "never answers a prompt"
        );
        assert!(timers.all().iter().all(|t| t.waiting));
        let busy = timers.take_due(IDLE_RECHECK, |_| Readiness::Busy);
        assert_eq!(busy.len(), 1, "plain timer types into a busy agent");
        assert_eq!(timers.all().len(), 1);
        assert!(timers.all()[0].request.when_idle);
        assert_eq!(
            timers.take_due(IDLE_RECHECK * 2, |_| Readiness::Idle).len(),
            1
        );
    }
}
