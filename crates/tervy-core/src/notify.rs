//! Decides which session status changes deserve a desktop notification.
//! Pure state machine: the supervisor feeds every published SessionInfo and
//! the app posts the resulting notices (after its own focus and settings
//! checks). The first observation of a session never notifies, so restored
//! or freshly opened sessions stay quiet.
use crate::agent;
use crate::supervisor::{SessionId, SessionInfo, SessionStatus};
use std::collections::BTreeMap;
use std::time::Duration;

/// Repeated crash-and-retry notices for one process are limited to one per
/// window; giving up always notifies.
const CRASH_THROTTLE: Duration = Duration::from_secs(60);
/// A restarted process must stay up this long before "running again" is
/// announced; a spawn alone proves nothing for a process that dies at boot.
pub const RECOVERY_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    /// Exited with an error; `retrying` when a restart is scheduled.
    ProcessFailed {
        retrying: bool,
    },
    /// Restart policy stopped retrying after a crash loop. Exhausted
    /// `max_retries` arrives as a plain `ProcessFailed { retrying: false }`.
    ProcessGaveUp,
    /// Still running RECOVERY_WAIT after restarting from a notified crash.
    ProcessRecovered,
    AgentNeedsAttention,
    AgentFinished,
    AgentTurnFailed,
}

impl NoticeKind {
    pub fn is_process(self) -> bool {
        matches!(
            self,
            Self::ProcessFailed { .. } | Self::ProcessGaveUp | Self::ProcessRecovered
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub session: SessionId,
    pub kind: NoticeKind,
    pub title: String,
    pub body: String,
}

#[derive(Default)]
struct Seen {
    status: Option<SessionStatus>,
    agent: Option<agent::Status>,
    /// A crash notice was shown, so recovery is worth announcing.
    crash_notified: bool,
    last_crash_notice: Option<Duration>,
    /// Recovery notice held until the process has stayed up.
    pending_recovery: Option<(Duration, Notice)>,
    /// Record the next change without notifying (an inferred status expired).
    quiet: bool,
}

#[derive(Default)]
pub struct Notifier {
    seen: BTreeMap<SessionId, Seen>,
}

impl Notifier {
    /// `retrying`: a process restart is scheduled. `project` is the display
    /// name used in the body.
    pub fn observe(
        &mut self,
        info: &SessionInfo,
        retrying: bool,
        project: &str,
        now: Duration,
    ) -> Option<Notice> {
        let first = !self.seen.contains_key(&info.id);
        let seen = self.seen.entry(info.id).or_default();
        let previous = seen.status.replace(info.status.clone());
        let previous_agent = std::mem::replace(
            &mut seen.agent,
            info.agent.as_ref().map(|agent| agent.status.clone()),
        );
        if first || std::mem::take(&mut seen.quiet) {
            return None;
        }
        if info.status != SessionStatus::Running {
            seen.pending_recovery = None;
        }
        let notice = |kind, title: String, body: String| Notice {
            session: info.id,
            kind,
            title,
            body,
        };
        if info.process.is_some() {
            let was_failed = matches!(previous, Some(SessionStatus::Failed(_)));
            match &info.status {
                SessionStatus::Failed(reason) if !was_failed => {
                    let gave_up = !retrying && reason.starts_with("Crash loop");
                    if gave_up {
                        seen.crash_notified = false;
                        return Some(notice(
                            NoticeKind::ProcessGaveUp,
                            format!("{} keeps crashing", info.name),
                            format!("{project} · {reason}"),
                        ));
                    }
                    if retrying
                        && seen
                            .last_crash_notice
                            .is_some_and(|last| now.saturating_sub(last) < CRASH_THROTTLE)
                    {
                        seen.crash_notified = false;
                        return None;
                    }
                    seen.last_crash_notice = Some(now);
                    seen.crash_notified = retrying;
                    return Some(notice(
                        NoticeKind::ProcessFailed { retrying },
                        format!("{} stopped", info.name),
                        format!(
                            "{project} · {reason}{}",
                            if retrying { " · restarting" } else { "" }
                        ),
                    ));
                }
                SessionStatus::Running if seen.crash_notified => {
                    seen.crash_notified = false;
                    seen.pending_recovery = Some((
                        now + RECOVERY_WAIT,
                        notice(
                            NoticeKind::ProcessRecovered,
                            format!("{} is running again", info.name),
                            project.to_owned(),
                        ),
                    ));
                }
                SessionStatus::Stopped => seen.crash_notified = false,
                _ => {}
            }
            return None;
        }
        let agent = info.agent.as_ref()?;
        let status = &agent.status;
        if previous_agent.as_ref() == Some(status) {
            return None;
        }
        let label = agent.record.provider.label();
        match status {
            agent::Status::NeedsApproval | agent::Status::Attention => Some(notice(
                NoticeKind::AgentNeedsAttention,
                format!("{} needs your attention", info.name),
                if *status == agent::Status::NeedsApproval {
                    format!("{project} · {label} is waiting for approval")
                } else {
                    format!("{project} · {label}")
                },
            )),
            agent::Status::Idle
                if matches!(
                    previous_agent,
                    Some(agent::Status::Working | agent::Status::ActiveInferred)
                ) =>
            {
                Some(notice(
                    NoticeKind::AgentFinished,
                    format!("{} finished", info.name),
                    format!("{project} · {label}"),
                ))
            }
            agent::Status::TurnFailed => Some(notice(
                NoticeKind::AgentTurnFailed,
                format!("{} hit an error", info.name),
                format!("{project} · {label}"),
            )),
            _ => None,
        }
    }

    /// Earliest held recovery notice, for the supervisor's timer.
    pub fn next_due(&self) -> Option<Duration> {
        self.seen
            .values()
            .filter_map(|seen| seen.pending_recovery.as_ref().map(|(due, _)| *due))
            .min()
    }

    /// Recovery notices whose process stayed up until `now`.
    pub fn take_due(&mut self, now: Duration) -> Vec<Notice> {
        self.seen
            .values_mut()
            .filter(|seen| {
                seen.pending_recovery
                    .as_ref()
                    .is_some_and(|(due, _)| now >= *due)
            })
            .filter_map(|seen| seen.pending_recovery.take().map(|(_, notice)| notice))
            .collect()
    }

    /// The next observed change for `id` updates state silently.
    pub fn quiet_next(&mut self, id: SessionId) {
        if let Some(seen) = self.seen.get_mut(&id) {
            seen.quiet = true;
        }
    }

    pub fn forget(&mut self, id: SessionId) {
        self.seen.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::LaunchId;

    fn process(status: SessionStatus) -> SessionInfo {
        SessionInfo {
            agent: None,
            process: Some("horizon".into()),
            config_changed: false,
            pid: None,
            id: SessionId(7),
            launch: LaunchId(1),
            project: "app".into(),
            name: "Horizon".into(),
            status,
        }
    }

    fn failed(reason: &str) -> SessionStatus {
        SessionStatus::Failed(reason.into())
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn first_observation_and_user_stops_are_quiet() {
        let mut n = Notifier::default();
        assert_eq!(
            n.observe(&process(failed("Exited with 1")), false, "App", secs(0)),
            None
        );
        assert_eq!(
            n.observe(&process(SessionStatus::Starting), false, "App", secs(1)),
            None
        );
        assert_eq!(
            n.observe(&process(SessionStatus::Running), false, "App", secs(1)),
            None
        );
        assert_eq!(
            n.observe(&process(SessionStatus::Stopping), false, "App", secs(2)),
            None
        );
        assert_eq!(
            n.observe(&process(SessionStatus::Stopped), false, "App", secs(2)),
            None
        );
    }

    #[test]
    fn crash_retry_recovery_and_give_up() {
        let mut n = Notifier::default();
        n.observe(&process(SessionStatus::Running), false, "App", secs(0));
        let crash = n
            .observe(&process(failed("Exited with 1")), true, "App", secs(1))
            .unwrap();
        assert_eq!(crash.kind, NoticeKind::ProcessFailed { retrying: true });
        assert_eq!(crash.title, "Horizon stopped");
        assert_eq!(crash.body, "App · Exited with 1 · restarting");
        // Still failed while waiting for the retry: no repeat.
        assert_eq!(
            n.observe(&process(failed("Exited with 1")), true, "App", secs(2)),
            None
        );
        n.observe(&process(SessionStatus::Starting), false, "App", secs(3));
        // A spawn is not a recovery: the notice waits for RECOVERY_WAIT.
        assert_eq!(
            n.observe(&process(SessionStatus::Running), false, "App", secs(3)),
            None
        );
        assert_eq!(n.next_due(), Some(secs(3) + RECOVERY_WAIT));
        assert!(n.take_due(secs(5)).is_empty());
        let back = n.take_due(secs(13));
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].kind, NoticeKind::ProcessRecovered);
        assert_eq!(n.next_due(), None);
        // A second crash inside the throttle window stays quiet, and so does
        // its recovery.
        assert_eq!(
            n.observe(&process(failed("Exited with 1")), true, "App", secs(20)),
            None
        );
        assert_eq!(
            n.observe(&process(SessionStatus::Running), false, "App", secs(22)),
            None
        );
        assert_eq!(n.next_due(), None);
        // Giving up always notifies.
        let gave_up = n
            .observe(
                &process(failed(
                    "Crash loop: five failures in 60 seconds; Start to try again",
                )),
                false,
                "App",
                secs(23),
            )
            .unwrap();
        assert_eq!(gave_up.kind, NoticeKind::ProcessGaveUp);
        // After the throttle window, crashes notify again.
        n.observe(&process(SessionStatus::Running), false, "App", secs(100));
        assert!(
            n.observe(&process(failed("Exited with 2")), true, "App", secs(101))
                .is_some()
        );
    }

    #[test]
    fn a_process_that_dies_at_boot_never_reports_recovery() {
        let mut n = Notifier::default();
        n.observe(&process(SessionStatus::Running), false, "App", secs(0));
        assert!(
            n.observe(&process(failed("Exited with 1")), true, "App", secs(1))
                .is_some()
        );
        n.observe(&process(SessionStatus::Running), false, "App", secs(2));
        assert!(n.next_due().is_some());
        // Dies again before RECOVERY_WAIT: the held notice is dropped.
        n.observe(&process(SessionStatus::Stopping), false, "App", secs(3));
        n.observe(&process(failed("Exited with 1")), true, "App", secs(3));
        assert_eq!(n.next_due(), None);
        assert!(n.take_due(secs(60)).is_empty());
    }

    #[test]
    fn failure_without_restart_policy_notifies_without_retry_note() {
        let mut n = Notifier::default();
        n.observe(&process(SessionStatus::Running), false, "App", secs(0));
        let notice = n
            .observe(&process(failed("Exited with 1")), false, "App", secs(1))
            .unwrap();
        assert_eq!(notice.kind, NoticeKind::ProcessFailed { retrying: false });
        assert_eq!(notice.body, "App · Exited with 1");
        assert_eq!(
            n.observe(&process(SessionStatus::Running), false, "App", secs(2)),
            None
        );
    }

    fn agent(status: agent::Status) -> SessionInfo {
        let record = agent::Record {
            id: "10000000-0000-4000-8000-000000000001".into(),
            project: "app".into(),
            name: "Claude".into(),
            cwd: std::env::temp_dir(),
            role: agent::Role::Primary,
            launch_args: vec![],
            provider: agent::Provider::Claude,
            session_id: None,
            parent: None,
            snapshot_at: None,
        };
        SessionInfo {
            agent: Some(agent::Info { record, status }),
            process: None,
            config_changed: false,
            pid: None,
            id: SessionId(9),
            launch: LaunchId(1),
            project: "app".into(),
            name: "Claude".into(),
            status: SessionStatus::Running,
        }
    }

    #[test]
    fn agent_attention_finish_and_failure() {
        let mut n = Notifier::default();
        assert_eq!(
            n.observe(&agent(agent::Status::Idle), false, "App", secs(0)),
            None
        );
        assert_eq!(
            n.observe(&agent(agent::Status::Idle), false, "App", secs(0)),
            None
        );
        // Idle without a preceding turn is not "finished".
        n.observe(&agent(agent::Status::Working), false, "App", secs(1));
        let ask = n
            .observe(&agent(agent::Status::NeedsApproval), false, "App", secs(2))
            .unwrap();
        assert_eq!(ask.kind, NoticeKind::AgentNeedsAttention);
        assert!(ask.body.contains("waiting for approval"));
        // Repeated status is not a new event.
        assert_eq!(
            n.observe(&agent(agent::Status::NeedsApproval), false, "App", secs(3)),
            None
        );
        n.observe(&agent(agent::Status::Working), false, "App", secs(4));
        let done = n
            .observe(&agent(agent::Status::Idle), false, "App", secs(5))
            .unwrap();
        assert_eq!(done.kind, NoticeKind::AgentFinished);
        assert_eq!(done.title, "Claude finished");
        let failed = n
            .observe(&agent(agent::Status::TurnFailed), false, "App", secs(6))
            .unwrap();
        assert_eq!(failed.kind, NoticeKind::AgentTurnFailed);
        // A Codex inferred status that expires is not a finished turn.
        n.observe(&agent(agent::Status::ActiveInferred), false, "App", secs(7));
        n.quiet_next(SessionId(9));
        assert_eq!(
            n.observe(&agent(agent::Status::Idle), false, "App", secs(8)),
            None
        );
        n.observe(&agent(agent::Status::ActiveInferred), false, "App", secs(9));
        assert!(
            n.observe(&agent(agent::Status::Idle), false, "App", secs(10))
                .is_some()
        );
        n.forget(SessionId(9));
        assert_eq!(
            n.observe(&agent(agent::Status::Attention), false, "App", secs(7)),
            None
        );
    }
}
