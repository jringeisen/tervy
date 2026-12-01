//! One actor owns every PTY. Views hold only cheap terminal handles and send
//! commands; no view destructor kills a process. Lifecycle callbacks use the
//! actor mailbox, while output/wakeups go directly to the terminal view.
use crate::config::{self, Config};
use crate::env::ShellEnvironment;
use crate::{
    agent::{self, AgentProvider},
    ipc, layout, mcp, meetings, notes, skills, templates, timers, todos,
};
use crate::{
    process,
    store::{Orphan, Store},
};
use notify::Watcher;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tervy_term::{
    Dimensions, SpawnSpec, TerminalEvents, TerminalHandle, TerminalSession, TerminalSignal,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SessionId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaunchId(pub u64);
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    Stopped,
    Starting,
    Running,
    Stopping,
    Exited { code: Option<i32> },
    Failed(String),
}
/// A scheduled timer as the app lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimerInfo {
    pub id: u64,
    pub session: SessionId,
    pub created_by: String,
    pub message: String,
    /// Time left until the next send when this list was published; the app
    /// counts down from its own clock.
    pub due_in: Duration,
    pub waiting: bool,
    pub when_idle: bool,
    pub every_minutes: Option<u64>,
}

/// set_timer calls allowed per agent per hour: an agent re-arming a timer
/// every turn cannot run unattended for long.
const AGENT_TIMERS_PER_HOUR: usize = 10;

/// Return goes in its own write after the pasted text: TUIs that read a
/// paste as one block would otherwise take the Return as part of it.
const TIMER_ENTER_DELAY: Duration = Duration::from_millis(150);

/// MCP start/restart/stop calls allowed per agent per minute.
const PROCESS_ACTIONS_PER_MINUTE: usize = 20;

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub agent: Option<agent::Info>,
    pub process: Option<String>,
    pub config_changed: bool,
    pub pid: Option<u32>,
    pub id: SessionId,
    pub launch: LaunchId,
    pub project: String,
    pub name: String,
    pub status: SessionStatus,
}

pub enum Command {
    ListSkills {
        query: String,
        limit: usize,
        offset: usize,
    },
    ReadSkill(String),
    ReadSkillFile {
        id: String,
        path: String,
    },
    WriteSkill(skills::Write),
    WriteSkillFile(skills::FileWrite),
    DeleteSkill {
        id: String,
        revision: String,
    },
    ResolveSkillDelete {
        request_id: u64,
        approved: bool,
    },
    ListMeetings,
    StartMeeting {
        notes_delivery: meetings::NotesDelivery,
    },
    StopMeeting,
    RetryMeeting(String),
    OpenMeetingAudio {
        id: String,
        microphone: bool,
    },
    SaveMeetingNotes {
        id: String,
        notes: String,
    },
    RenameMeeting {
        id: String,
        title: String,
    },
    DeleteMeetingAudio(String),
    DeleteMeeting(String),
    /// Type a message into a session later; see timers.rs.
    SetTimer {
        session: SessionId,
        request: timers::Request,
    },
    CancelTimer(u64),
    /// All prompt templates; replies are Template* events.
    ListTemplates,
    WriteTemplate(templates::Write),
    DeleteTemplate {
        id: String,
        revision: i64,
    },
    /// Per-project todos. Every reply is a Todo* event for that project.
    ListTodos {
        project: String,
    },
    ReadTodo {
        project: String,
        id: String,
    },
    WriteTodo {
        project: String,
        write: todos::Write,
    },
    CommentTodo {
        project: String,
        id: String,
        body: String,
    },
    DeleteTodo {
        project: String,
        id: String,
        revision: i64,
    },
    ListNotes {
        query: String,
        limit: usize,
        offset: usize,
    },
    ReadNote(String),
    WriteNote(notes::Write),
    DeleteNote {
        id: String,
        revision: i64,
    },
    ResolveNoteDelete {
        request_id: u64,
        approved: bool,
    },
    NewAgent {
        project: String,
        picker: bool,
        provider: agent::Provider,
    },
    NewAgentWithArgs {
        project: String,
        picker: bool,
        provider: agent::Provider,
        args: Vec<String>,
    },
    Customize {
        project: String,
        provider: agent::Provider,
        request: String,
    },
    ReviewCustomization,
    ApplyCustomization(String),
    UndoCustomization,
    ResumeAgent(SessionId),
    ResumeAgentWithArgs(SessionId, Vec<String>),
    ForkAgent {
        parent: SessionId,
        question: String,
    },
    AgentInput {
        id: SessionId,
        launch: LaunchId,
        enter: bool,
    },
    AgentBell {
        id: SessionId,
        launch: LaunchId,
    },
    AgentTitle {
        id: SessionId,
        launch: LaunchId,
        title: String,
    },
    AgentExitSummary {
        id: SessionId,
        launch: LaunchId,
        session_id: String,
    },
    RemoveSession(SessionId),
    RemoveProject(String),
    SaveLayout(layout::Layout),
    Restore,
    NewTerminalPreset {
        project: String,
        name: String,
    },
    NewShell {
        project: String,
        size: Dimensions,
    },
    Close {
        id: SessionId,
        confirmed: Option<LaunchId>,
    },
    Restart(SessionId),
    Start(SessionId),
    Stop(SessionId),
    StartAll(String),
    StopAll(String),
    ProjectOpened(String),
    ShowOrphans,
    ResolveOrphans {
        kill: bool,
    },
    Rename {
        id: SessionId,
        name: String,
    },
    AddProject(PathBuf),
    AddProcess {
        project: String,
        name: String,
        command: String,
    },
    EditProcess {
        project: String,
        process: String,
        name: String,
        command: String,
        autostart: bool,
    },
    ReloadConfig,
    Shutdown,
}
pub enum CoreEvent {
    SkillsChanged,
    SkillsListed {
        query: String,
        offset: usize,
        items: Vec<skills::Summary>,
        source_counts: BTreeMap<String, usize>,
    },
    SkillRead {
        id: String,
        skill: skills::Skill,
    },
    SkillFileRead {
        id: String,
        path: String,
        content: String,
        revision: String,
    },
    SkillSaved {
        skill: skills::Skill,
        from_ui: bool,
    },
    SkillFileSaved {
        id: String,
        path: String,
        revision: String,
    },
    SkillDeleted(String),
    SkillDeleteApproval {
        request_id: u64,
        title: String,
        agent: String,
    },
    SkillError(String),
    MeetingsListed(Vec<meetings::Meeting>),
    MeetingUpdated(meetings::Meeting),
    MeetingDeleted(String),
    MeetingError(String),
    NotesListed {
        query: String,
        offset: usize,
        items: Vec<notes::Summary>,
    },
    NoteRead {
        id: String,
        note: Option<notes::Note>,
    },
    NoteSaved {
        note: notes::Note,
        from_ui: bool,
    },
    NoteDeleted(String),
    NoteDeleteApproval {
        request_id: u64,
        title: String,
        agent: String,
    },
    /// An agent started, restarted or stopped a process through MCP. The
    /// app shows a notice; no confirmation is asked (user decision).
    AgentProcessAction {
        agent: String,
        process: String,
        action: &'static str,
    },
    NoteError(String),
    TodosListed {
        project: String,
        items: Vec<todos::Summary>,
    },
    TodoRead {
        project: String,
        id: String,
        todo: Option<todos::Todo>,
    },
    /// `from_ui` false when an agent made the change.
    TodoSaved {
        todo: todos::Todo,
        from_ui: bool,
    },
    TodoDeleted {
        project: String,
        id: String,
    },
    TodoError(String),
    /// Every scheduled timer, after any change.
    TimersChanged(Vec<TimerInfo>),
    /// Something the user should see in passing: a timer sent, an agent set
    /// a timer, a timer could not be delivered.
    Notice(String),
    TemplatesListed(Vec<templates::Template>),
    TemplateSaved(templates::Template),
    TemplateError(String),
    /// Approximate physical footprint of the session process tree, in bytes.
    /// Launch identity prevents delayed samples from attaching to a restart.
    MemoryUsage(Vec<(SessionId, LaunchId, Option<u64>)>),
    /// A status change worth a desktop notification; the app applies focus
    /// and settings filters before posting.
    Notify(crate::notify::Notice),
    Restored {
        saved: bool,
        layout: layout::Layout,
        keys: BTreeMap<String, SessionId>,
    },
    Orphans(Vec<Orphan>),
    CustomizationPreview(crate::customization::Preview),
    CustomizationApplied {
        undone: bool,
    },
    Config(Config),
    ConfigError(String),
    ProjectAdded(String),
    ProcessAdded(String),
    ProcessEdited {
        project: String,
        process: String,
    },
    ProcessAddFailed {
        project: String,
        error: String,
    },
    ProjectRemoved(String),
    SessionChanged(SessionInfo),
    SessionStarted {
        info: SessionInfo,
        handle: TerminalHandle,
        events: TerminalEvents,
        warning: Option<String>,
        spawn_started: Option<Instant>,
    },
    SessionClosed(SessionId),
    ConfirmClose {
        id: SessionId,
        launch: LaunchId,
        job: String,
    },
    ShutdownProgress {
        remaining: usize,
    },
    ShutdownComplete {
        clean: bool,
    },
}

#[derive(Clone)]
pub struct SupervisorHandle {
    sender: mpsc::Sender<Message>,
}
impl SupervisorHandle {
    pub fn send(&self, command: Command) {
        let _ = self.sender.send(Message::Command(command));
    }
}
pub struct Supervisor {
    pub handle: SupervisorHandle,
    pub events: async_channel::Receiver<CoreEvent>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Supervisor {
    pub fn start(path: PathBuf, probe: Option<String>) -> std::io::Result<Self> {
        Self::start_with_helper(path, probe, std::env::current_exe()?)
    }
    /// Explicit helper location supports bundled binaries and headless contract
    /// tests. Production uses its own executable; no helper path enters TOML.
    pub fn start_with_helper(
        path: PathBuf,
        probe: Option<String>,
        helper: PathBuf,
    ) -> std::io::Result<Self> {
        if !helper.is_absolute() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Hook helper must be an absolute path",
            ));
        }
        let (sender, receiver) = mpsc::channel();
        let (events, event_rx) = async_channel::unbounded();
        let handle = SupervisorHandle {
            sender: sender.clone(),
        };
        let thread = std::thread::Builder::new()
            .name("tervy-supervisor".into())
            .spawn(move || {
                let mut actor = Actor::new(path, probe, sender, events);
                actor.helper = Some(helper);
                actor.run(receiver);
            })?;
        Ok(Self {
            handle,
            events: event_rx,
            thread: Some(thread),
        })
    }
}
impl Drop for Supervisor {
    fn drop(&mut self) {
        self.handle.send(Command::Shutdown);
        // Application runtime has already returned; never called in a view.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Message {
    Meeting {
        id: String,
        update: meetings::Update,
    },
    Mcp(mcp::Request),
    MemorySampled(Vec<(SessionId, LaunchId, Option<u64>)>),
    HooksReady,
    Reaped {
        id: SessionId,
        launch: LaunchId,
        result: Result<TerminalHandle, String>,
    },
    Command(Command),
    ConfigChanged,
    SkillsChanged,
    WatchError(String),
    Spawned {
        id: SessionId,
        launch: LaunchId,
        result: Box<Result<(TerminalSession, TerminalEvents), String>>,
        warning: Option<String>,
        spawn_started: Option<Instant>,
    },
    Lifecycle {
        id: SessionId,
        launch: LaunchId,
        signal: TerminalSignal,
    },
}

pub trait Clock: Send {
    fn now(&self) -> Duration;
}
struct SystemClock(Instant);
impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

#[derive(Clone, Debug)]
struct StopPlan {
    started: Duration,
    next_check: Duration,
    stage: u8,
    first_signal: i32,
    term_after: Duration,
    kill_after: Duration,
}
impl StopPlan {
    fn new(now: Duration) -> Self {
        Self {
            started: now,
            next_check: now,
            stage: 0,
            first_signal: libc::SIGHUP,
            term_after: Duration::from_secs(2),
            kill_after: Duration::from_secs(5),
        }
    }
    fn for_process(now: Duration, spec: &config::ProcessSpec) -> Self {
        let mut plan = Self::new(now);
        plan.first_signal = match spec.stop_signal.as_str() {
            "SIGTERM" => libc::SIGTERM,
            "SIGHUP" => libc::SIGHUP,
            _ => libc::SIGINT,
        };
        plan.term_after = Duration::from_secs(spec.stop_timeout_secs);
        plan.kill_after = plan.term_after + Duration::from_secs(3);
        plan
    }
    fn for_agent(now: Duration) -> Self {
        let mut stop = Self::new(now);
        stop.first_signal = libc::SIGTERM;
        stop.term_after = Duration::from_secs(3);
        stop.kill_after = Duration::from_secs(3);
        stop
    }
    fn due_signal(&mut self, now: Duration) -> Option<i32> {
        let age = now.saturating_sub(self.started);
        let next = if age >= self.kill_after {
            3
        } else if age >= self.term_after {
            2
        } else {
            1
        };
        if next > self.stage {
            self.stage = next;
            Some(match next {
                1 => self.first_signal,
                2 => libc::SIGTERM,
                _ => libc::SIGKILL,
            })
        } else if self.stage == 3 {
            Some(libc::SIGKILL)
        } else {
            None
        }
    }
}
struct Entry {
    agent: Option<agent::Runtime>,
    cwd: Option<PathBuf>,
    process: Option<process::Runtime>,
    desired: Option<config::ProcessSpec>,
    history: Option<TerminalHandle>,
    joining: bool,
    info: SessionInfo,
    session: Option<TerminalSession>,
    size: Dimensions,
    stopping: Option<StopPlan>,
    close: bool,
    restart: bool,
    drained: bool,
    exited: bool,
}
struct Actor {
    scheduled: timers::Timers,
    /// Codex agents whose Idle came from the inactivity guess, not a
    /// reported turn end; that never releases a "when idle" timer.
    guessed_idle: BTreeSet<SessionId>,
    /// Recent set_timer calls per agent ID, for rate limiting.
    timer_sets: BTreeMap<String, std::collections::VecDeque<Duration>>,
    /// Return keys owed to sessions that just received a timer's text.
    timer_enters: Vec<(Duration, SessionId, LaunchId)>,
    /// Recent MCP process-control actions per agent ID, for rate limiting.
    process_actions: BTreeMap<String, std::collections::VecDeque<Duration>>,
    /// `changed` takes `&self`; notification state is its only mutation.
    notifier: std::cell::RefCell<crate::notify::Notifier>,
    meeting_stop: Option<(String, mpsc::Sender<()>)>,
    mcp: Option<mcp::Server>,
    pending_note_deletes: BTreeMap<u64, (mcp::Request, Duration)>,
    pending_skill_deletes: BTreeMap<u64, (mcp::Request, Duration)>,
    next_library_delete: u64,
    memory_due: Option<Duration>,
    memory_sampling: bool,
    // Removal is permanent metadata deletion; close alone only dismisses a tab.
    helper: Option<PathBuf>,
    removing: BTreeSet<SessionId>,
    hooks: Option<ipc::Server>,
    layout_due: Option<Duration>,
    pending_layout: Option<layout::Layout>,
    restored: bool,
    store: Option<Store>,
    orphans: Vec<Orphan>,
    recovery_pending: bool,
    orphan_kill_at: Option<Duration>,
    orphan_check_at: Option<Duration>,
    opened: BTreeSet<String>,
    path: PathBuf,
    probe: Option<String>,
    config: Config,
    entries: BTreeMap<SessionId, Entry>,
    sender: mpsc::Sender<Message>,
    events: async_channel::Sender<CoreEvent>,
    clock: Box<dyn Clock>,
    next_id: u64,
    next_launch: u64,
    config_due: Option<Duration>,
    codex_scan_at: Option<Duration>,
    shutdown_deadline: Option<Duration>,
    watcher: Option<notify::RecommendedWatcher>,
    skill_watcher: Option<notify::RecommendedWatcher>,
    skills_due: Option<Duration>,
}
impl Actor {
    fn new(
        path: PathBuf,
        probe: Option<String>,
        sender: mpsc::Sender<Message>,
        events: async_channel::Sender<CoreEvent>,
    ) -> Self {
        Self {
            meeting_stop: None,
            mcp: None,
            pending_note_deletes: BTreeMap::new(),
            pending_skill_deletes: BTreeMap::new(),
            next_library_delete: 1,
            memory_due: None,
            memory_sampling: false,
            helper: None,
            removing: BTreeSet::new(),
            hooks: None,
            layout_due: None,
            pending_layout: None,
            restored: false,
            store: None,
            orphans: vec![],
            recovery_pending: false,
            orphan_kill_at: None,
            orphan_check_at: None,
            opened: BTreeSet::new(),
            path,
            probe,
            config: Config::default(),
            entries: BTreeMap::new(),
            sender,
            events,
            clock: Box::new(SystemClock(Instant::now())),
            next_id: 1,
            next_launch: 1,
            config_due: None,
            codex_scan_at: None,
            shutdown_deadline: None,
            watcher: None,
            skill_watcher: None,
            skills_due: None,
            notifier: Default::default(),
            process_actions: BTreeMap::new(),
            scheduled: timers::Timers::default(),
            guessed_idle: BTreeSet::new(),
            timer_sets: BTreeMap::new(),
            timer_enters: Vec::new(),
        }
    }
    fn emit(&self, event: CoreEvent) {
        let _ = self.events.try_send(event);
    }
    /// Feed a published status to the notifier. Call for every SessionInfo
    /// the app receives, including SessionStarted, so recoveries are seen.
    fn notice(&self, info: &SessionInfo) -> Option<crate::notify::Notice> {
        let retrying = self
            .entries
            .get(&info.id)
            .and_then(|entry| entry.process.as_ref())
            .is_some_and(|process| process.retry_at.is_some());
        let project = self
            .config
            .projects
            .iter()
            .find(|project| project.id == info.project)
            .map_or(info.project.as_str(), |project| project.name.as_str());
        self.notifier
            .borrow_mut()
            .observe(info, retrying, project, self.clock.now())
    }
    fn changed(&self, id: SessionId) {
        if let Some(entry) = self.entries.get(&id) {
            let mut info = entry.info.clone();
            info.agent = entry.agent.as_ref().map(|runtime| runtime.info.clone());
            if let Some(process) = &entry.process {
                info.status = process.state.clone();
            }
            let notice = self.notice(&info);
            self.emit(CoreEvent::SessionChanged(info));
            if let Some(notice) = notice {
                self.emit(CoreEvent::Notify(notice));
            }
        }
    }
    fn load_config(&mut self) {
        match config::initialize(&self.path).and_then(|_| config::read(&self.path)) {
            Ok(config) => {
                self.config = config;
                self.emit(CoreEvent::Config(self.config.clone()));
                self.sync_processes();
            }
            Err(error) => self.emit(CoreEvent::ConfigError(error)),
        }
    }
    fn run(mut self, receiver: mpsc::Receiver<Message>) {
        if self.probe.is_some() {
            self.config.projects.push(config::Project {
                id: "probe".into(),
                name: "Tervy".into(),
                path: std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()),
                processes: vec![],
                terminals: vec![],
                agents: config::AgentDefaults::default(),
            });
            if self.probe.as_deref() == Some("many") {
                for id in ["probe2", "probe3"] {
                    let mut project = self.config.projects[0].clone();
                    project.id = id.into();
                    project.name = id.into();
                    self.config.projects.push(project);
                }
            }
            // Library smoke probes need a store; keep it in memory so a
            // benchmark never touches the owner's state.db.
            if self.probe.as_deref() == Some("library") {
                self.store = Store::open(std::path::Path::new(":memory:")).ok();
            }
            self.emit(CoreEvent::Config(self.config.clone()));
        } else {
            if let Err(error) = config::initialize(&self.path) {
                self.emit(CoreEvent::ConfigError(error));
            }
            match Store::open(&self.path.with_file_name("state.db")) {
                Ok(store) => {
                    match store.survivors() {
                        Ok(orphans) => {
                            self.recovery_pending = !orphans.is_empty();
                            self.orphans = orphans;
                        }
                        Err(error) => {
                            self.emit(CoreEvent::ConfigError(error));
                            self.recovery_pending = true;
                        }
                    }
                    self.store = Some(store);
                    self.list_skills(String::new(), 100, 0);
                    self.list_notes(String::new(), 100, 0);
                    self.recover_meetings();
                }
                Err(error) => self.emit(CoreEvent::ConfigError(format!(
                    "Session ledger unavailable: {error}"
                ))),
            }
            self.load_config();
            let sender = self.sender.clone();
            match ipc::Server::bind(
                self.path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new(".")),
                move || {
                    let _ = sender.send(Message::HooksReady);
                },
            ) {
                Ok(server) => self.hooks = Some(server),
                Err(error) => self.emit(CoreEvent::ConfigError(format!(
                    "Hook server unavailable: {error}"
                ))),
            }
            if let Some(hook) = &self.hooks {
                let sender = self.sender.clone();
                match mcp::Server::bind(hook.path.with_file_name("mcp.sock"), move |request| {
                    let _ = sender.send(Message::Mcp(request));
                }) {
                    Ok(server) => self.mcp = Some(server),
                    Err(error) => self.emit(CoreEvent::ConfigError(format!(
                        "MCP bridge unavailable: {error}"
                    ))),
                }
            }
            if self.recovery_pending && !self.orphans.is_empty() {
                self.emit(CoreEvent::Orphans(self.orphans.clone()));
            }
            // FSEvents reports canonical paths (e.g. /private/var, not /var).
            if let Ok(path) = self.path.canonicalize() {
                self.path = path;
            }
            let sender = self.sender.clone();
            let path = self.path.clone();
            match notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                match result {
                    Ok(event) if event.paths.contains(&path) => {
                        let _ = sender.send(Message::ConfigChanged);
                    }
                    Err(error) => {
                        let _ = sender.send(Message::WatchError(error.to_string()));
                    }
                    _ => {}
                }
            }) {
                Ok(mut watcher) => {
                    if let Some(parent) = self.path.parent() {
                        match watcher.watch(parent, notify::RecursiveMode::NonRecursive) {
                            Ok(()) => self.watcher = Some(watcher),
                            Err(error) => self.emit(CoreEvent::ConfigError(format!(
                                "Cannot watch config: {error}"
                            ))),
                        }
                    }
                }
                Err(error) => self.emit(CoreEvent::ConfigError(format!(
                    "Cannot watch config: {error}"
                ))),
            }
            self.watch_skill_roots();
        }
        loop {
            let now = self.clock.now();
            let next = self
                .entries
                .values()
                .filter_map(|entry| entry.stopping.as_ref().map(|stop| stop.next_check))
                .chain(
                    self.entries
                        .values()
                        .filter_map(|entry| {
                            entry.process.as_ref().and_then(|process| process.retry_at)
                        })
                        .filter(|_| {
                            !self.recovery_pending
                                && self.orphan_check_at.is_none()
                                && self.shutdown_deadline.is_none()
                        }),
                )
                .chain(
                    self.entries
                        .values()
                        .filter_map(|entry| entry.agent.as_ref().and_then(|agent| agent.decay_at)),
                )
                .chain(self.codex_scan_at)
                .chain(self.memory_due)
                .chain(self.orphan_check_at)
                .chain(self.config_due)
                .chain(self.skills_due)
                .chain(self.layout_due)
                .chain(self.pending_note_deletes.values().map(|(_, due)| *due))
                .chain(self.pending_skill_deletes.values().map(|(_, due)| *due))
                .chain(self.shutdown_deadline)
                .chain(self.notifier.borrow().next_due())
                .chain(self.scheduled.next_due())
                .chain(self.timer_enters.iter().map(|(due, _, _)| *due))
                .min();
            let message = match next {
                Some(deadline) => match receiver.recv_timeout(deadline.saturating_sub(now)) {
                    Ok(message) => Some(message),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(_) => break,
                },
                None => match receiver.recv() {
                    Ok(message) => Some(message),
                    Err(_) => break,
                },
            };
            if let Some(message) = message {
                self.message(message);
            }
            self.timers();
            self.sample_memory();
            if self.shutdown_deadline.is_some()
                && self.entries.is_empty()
                && self.orphan_check_at.is_none()
                && self.meeting_stop.is_none()
            {
                self.flush_layout();
                self.emit(CoreEvent::ShutdownComplete { clean: true });
                break;
            }
            if self
                .shutdown_deadline
                .is_some_and(|deadline| self.clock.now() >= deadline)
            {
                for entry in self.entries.values() {
                    if let Some(session) = &entry.session {
                        let _ = session.signal(libc::SIGKILL);
                    }
                }
                self.emit(CoreEvent::ShutdownComplete { clean: false });
                break;
            }
        }
    }
    fn message(&mut self, message: Message) {
        match message {
            Message::Meeting { id, update } => self.meeting_update(id, update),
            Message::Mcp(request) => self.mcp_request(request),
            Message::MemorySampled(samples) => {
                self.memory_sampling = false;
                self.memory_due = Some(self.clock.now() + Duration::from_secs(5));
                let samples = samples
                    .into_iter()
                    .filter(|(id, launch, _)| {
                        self.entries.get(id).is_some_and(|entry| {
                            entry.info.launch == *launch && entry.session.is_some() && !entry.exited
                        })
                    })
                    .collect();
                self.emit(CoreEvent::MemoryUsage(samples));
            }
            Message::HooksReady => self.hook_messages(),
            Message::Reaped { id, launch, result } => {
                if !self
                    .entries
                    .get(&id)
                    .is_some_and(|entry| entry.info.launch == launch)
                {
                    return;
                }
                match result {
                    Ok(history) => {
                        let entry = self.entries.get_mut(&id).expect("registered handoff");
                        entry.joining = false;
                        entry.history = Some(history);
                        if let Some(process) = &mut entry.process {
                            process.cleaned(self.clock.now());
                        }
                        self.complete_stop(id);
                    }
                    Err(error) => {
                        let entry = self.entries.get_mut(&id).expect("registered handoff");
                        entry.joining = false;
                        entry.info.status = SessionStatus::Failed(error.clone());
                        if let Some(runtime) = &mut entry.agent {
                            runtime.exited();
                        }
                        if let Some(process) = &mut entry.process {
                            process.fail(error);
                            entry.restart = false;
                        }
                        self.complete_stop(id);
                    }
                }
            }
            Message::ConfigChanged => {
                self.config_due = Some(self.clock.now() + Duration::from_millis(120))
            }
            Message::SkillsChanged => {
                self.skills_due = Some(self.clock.now() + Duration::from_millis(150));
            }
            Message::WatchError(error) => {
                self.emit(CoreEvent::ConfigError(format!("Config watcher: {error}")))
            }
            Message::Command(command) => self.command(command),
            Message::Spawned {
                id,
                launch,
                result,
                warning,
                spawn_started,
            } => {
                if !self
                    .entries
                    .get(&id)
                    .is_some_and(|entry| entry.info.launch == launch)
                {
                    return;
                }
                match *result {
                    Ok((session, events)) => {
                        let owner = self.owner(id);
                        let recorded = if self.probe.is_some() {
                            Ok(())
                        } else {
                            self.store
                                .as_ref()
                                .ok_or_else(|| {
                                    "Session ledger unavailable; refusing untracked spawn"
                                        .to_string()
                                })
                                .and_then(|store| store.insert(session.owned, launch.0, &owner))
                        };
                        if let Err(error) = recorded {
                            let entry = self.entries.get_mut(&id).expect("registered spawn");
                            entry.close = true;
                            entry.session = Some(session);
                            entry.stopping = Some(StopPlan::new(self.clock.now()));
                            self.emit(CoreEvent::ConfigError(error));
                            return;
                        }
                        let handle = session.handle.clone();
                        let entry = self.entries.get_mut(&id).expect("checked session");
                        entry.info.pid = Some(session.pid);
                        entry.session = Some(session);
                        if entry.stopping.is_none() && !entry.exited {
                            entry.info.status = SessionStatus::Running;
                        }
                        if let Some(process) = &mut entry.process {
                            process.spawned(self.clock.now());
                            entry.info.status = process.state.clone();
                        }
                        if let Some(runtime) = &mut entry.agent
                            && runtime.info.record.provider == agent::Provider::Codex
                        {
                            handle.track_output_activity();
                            if runtime.info.status == agent::Status::Launching {
                                runtime.info.status = agent::Status::Idle;
                                if matches!(runtime.request, agent::Request::Fork { .. }) {
                                    runtime.input(true, self.clock.now());
                                }
                            }
                        }
                        if let Some(runtime) = &mut entry.agent
                            && !runtime.info.record.provider.tracks_sessions()
                        {
                            runtime.info.status = agent::Status::Running;
                        }
                        entry.info.agent = entry.agent.as_ref().map(|runtime| runtime.info.clone());
                        self.arm_codex_scan();
                        let info = self.entries[&id].info.clone();
                        let notice = self.notice(&info);
                        self.emit(CoreEvent::SessionStarted {
                            info,
                            handle,
                            events,
                            warning,
                            spawn_started,
                        });
                        if let Some(notice) = notice {
                            self.emit(CoreEvent::Notify(notice));
                        }
                    }
                    Err(error) => {
                        let entry = self.entries.get_mut(&id).expect("checked session");
                        entry.exited = true;
                        entry.drained = true;
                        entry.info.status = SessionStatus::Failed(error.clone());
                        if let Some(runtime) = &mut entry.agent {
                            runtime.exited();
                        }
                        if let Some(process) = &mut entry.process {
                            process.spawn_failed(error, self.clock.now());
                            entry.info.status = process.state.clone();
                        }
                        if entry.close {
                            self.removing.remove(&id);
                            self.entries.remove(&id);
                            self.notifier.borrow_mut().forget(id);
                            self.drop_timers(id);
                            self.emit(CoreEvent::SessionClosed(id));
                        } else {
                            self.changed(id);
                        }
                    }
                }
            }
            Message::Lifecycle { id, launch, signal } => {
                if let Some(entry) = self.entries.get_mut(&id) {
                    if entry.info.launch != launch {
                        return;
                    }
                    match signal {
                        TerminalSignal::ChildExit(status) => {
                            entry.exited = true;
                            if let Some(runtime) = &mut entry.agent {
                                runtime.exited();
                            }
                            if let Some(process) = &mut entry.process {
                                process.exited(status.code());
                            }
                            if entry.stopping.is_none() {
                                entry.info.status = SessionStatus::Exited {
                                    code: status.code(),
                                };
                            }
                            // A dead shell may leave jobs holding its PTY. Clean
                            // those up even if the terminal never reaches EOF.
                            entry.stopping.get_or_insert_with(|| {
                                entry.process.as_ref().map_or_else(
                                    || {
                                        if entry.agent.is_some() {
                                            StopPlan::for_agent(self.clock.now())
                                        } else {
                                            StopPlan::new(self.clock.now())
                                        }
                                    },
                                    |process| {
                                        StopPlan::for_process(self.clock.now(), &process.spec)
                                    },
                                )
                            });
                        }
                        TerminalSignal::Exit => entry.drained = true,
                        TerminalSignal::Wakeup => {
                            unreachable!("output never enters the supervisor")
                        }
                    }
                    self.changed(id);
                }
            }
        }
    }
    /// The actor copies ownership identities; all process enumeration and
    /// memory syscalls run on one worker. Empty workspaces have no sampler
    /// timer, and at most one batch can be in flight during a slow OS query.
    fn sample_memory(&mut self) {
        if self.shutdown_deadline.is_some()
            || !self
                .entries
                .values()
                .any(|entry| entry.session.is_some() && !entry.exited)
        {
            self.memory_due = None;
            return;
        }
        if self.memory_sampling {
            return;
        }
        let now = self.clock.now();
        if self.memory_due.is_some_and(|due| due > now) {
            return;
        }
        let roots: Vec<_> = self
            .entries
            .values()
            .filter_map(|entry| {
                if entry.exited {
                    return None;
                }
                let session = entry.session.as_ref()?;
                Some((entry.info.id, entry.info.launch, session.owned_sessions()))
            })
            .collect();
        self.memory_due = None;
        self.memory_sampling = true;
        let sender = self.sender.clone();
        std::thread::spawn(move || {
            let groups: Vec<_> = roots
                .iter()
                .map(|(_, _, sessions)| sessions.clone())
                .collect();
            let totals = tervy_term::kill::memory_footprints(&groups);
            let samples = roots
                .into_iter()
                .zip(totals)
                .map(|((id, launch, _), bytes)| (id, launch, bytes))
                .collect();
            let _ = sender.send(Message::MemorySampled(samples));
        });
    }
    fn command(&mut self, command: Command) {
        if self.shutdown_deadline.is_some() && !matches!(command, Command::Shutdown) {
            return;
        }
        match command {
            Command::ListMeetings => self.list_meetings(),
            Command::StartMeeting { notes_delivery } => self.start_meeting(notes_delivery),
            Command::StopMeeting => self.stop_meeting(),
            Command::RetryMeeting(id) => self.retry_meeting(id),
            Command::OpenMeetingAudio { id, microphone } => self.open_meeting_audio(id, microphone),
            Command::SaveMeetingNotes { id, notes } => self.edit_meeting(id, |meeting| {
                if notes.len() > 512 * 1024 {
                    return Err("Notes exceed 512 KB".into());
                }
                meeting.notes = notes;
                Ok(())
            }),
            Command::RenameMeeting { id, title } => self.edit_meeting(id, |meeting| {
                let title = title.trim();
                if title.is_empty() || title.len() > 160 {
                    return Err("Meeting title must be 1–160 bytes".into());
                }
                meeting.title = title.into();
                Ok(())
            }),
            Command::DeleteMeetingAudio(id) => self.delete_meeting_audio(id),
            Command::DeleteMeeting(id) => self.delete_meeting(id),
            Command::ListSkills {
                query,
                limit,
                offset,
            } => self.list_skills(query, limit, offset),
            Command::ReadSkill(id) => match skills::Catalog::current().read(&id) {
                Ok(skill) => self.emit(CoreEvent::SkillRead { id, skill }),
                Err(error) => self.emit(CoreEvent::SkillError(error)),
            },
            Command::ReadSkillFile { id, path } => {
                match skills::Catalog::current().read_file(&id, &path) {
                    Ok((content, revision)) => self.emit(CoreEvent::SkillFileRead {
                        id,
                        path,
                        content,
                        revision,
                    }),
                    Err(error) => self.emit(CoreEvent::SkillError(error)),
                }
            }
            Command::WriteSkill(write) => match skills::Catalog::current().write(&write) {
                Ok(skill) => {
                    self.watch_skill_roots();
                    self.emit(CoreEvent::SkillSaved {
                        skill,
                        from_ui: true,
                    });
                    self.list_skills(String::new(), 100, 0);
                }
                Err(error) => self.emit(CoreEvent::SkillError(error)),
            },
            Command::WriteSkillFile(write) => match skills::Catalog::current().write_file(&write) {
                Ok(revision) => self.emit(CoreEvent::SkillFileSaved {
                    id: write.id,
                    path: write.path,
                    revision,
                }),
                Err(error) => self.emit(CoreEvent::SkillError(error)),
            },
            Command::DeleteSkill { id, revision } => {
                match skills::Catalog::current().delete(&id, &revision) {
                    Ok(()) => {
                        self.emit(CoreEvent::SkillDeleted(id));
                        self.list_skills(String::new(), 100, 0);
                    }
                    Err(error) => self.emit(CoreEvent::SkillError(error)),
                }
            }
            Command::ResolveSkillDelete {
                request_id,
                approved,
            } => self.resolve_skill_delete(request_id, approved),
            Command::SetTimer { session, request } => {
                if let Err(error) = self.set_timer(session, "You", request) {
                    self.emit(CoreEvent::Notice(error));
                }
            }
            Command::CancelTimer(id) => {
                if self.scheduled.cancel(id).is_some() {
                    self.timers_changed();
                }
            }
            Command::ListTemplates => self.list_templates(),
            Command::WriteTemplate(write) => {
                match self
                    .todo_store()
                    .and_then(|store| store.write_template(&write))
                {
                    Ok(template) => {
                        self.emit(CoreEvent::TemplateSaved(template));
                        self.list_templates();
                    }
                    Err(error) => self.emit(CoreEvent::TemplateError(error)),
                }
            }
            Command::DeleteTemplate { id, revision } => {
                match self
                    .todo_store()
                    .and_then(|store| store.delete_template(&id, revision))
                {
                    Ok(()) => self.list_templates(),
                    Err(error) => self.emit(CoreEvent::TemplateError(error)),
                }
            }
            Command::ListTodos { project } => self.list_todos(&project),
            Command::ReadTodo { project, id } => {
                match self
                    .todo_store()
                    .and_then(|store| store.read_todo(&project, &id))
                {
                    Ok(todo) => self.emit(CoreEvent::TodoRead { project, id, todo }),
                    Err(error) => self.emit(CoreEvent::TodoError(error)),
                }
            }
            Command::WriteTodo { project, write } => {
                match self
                    .todo_store()
                    .and_then(|store| store.write_todo(&project, &write))
                {
                    Ok(todo) => self.todo_saved(todo, true),
                    Err(error) => self.emit(CoreEvent::TodoError(error)),
                }
            }
            Command::CommentTodo { project, id, body } => {
                match self
                    .todo_store()
                    .and_then(|store| store.comment_todo(&project, &id, "You", &body))
                {
                    Ok(todo) => self.todo_saved(todo, true),
                    Err(error) => self.emit(CoreEvent::TodoError(error)),
                }
            }
            Command::DeleteTodo {
                project,
                id,
                revision,
            } => {
                match self
                    .todo_store()
                    .and_then(|store| store.delete_todo(&project, &id, revision))
                {
                    Ok(()) => {
                        self.emit(CoreEvent::TodoDeleted {
                            project: project.clone(),
                            id,
                        });
                        self.list_todos(&project);
                    }
                    Err(error) => self.emit(CoreEvent::TodoError(error)),
                }
            }
            Command::ListNotes {
                query,
                limit,
                offset,
            } => self.list_notes(query, limit, offset),
            Command::ReadNote(id) => {
                match self
                    .store
                    .as_ref()
                    .ok_or("Note store unavailable".to_string())
                    .and_then(|store| store.read_note(&id))
                {
                    Ok(note) => self.emit(CoreEvent::NoteRead { id, note }),
                    Err(error) => self.emit(CoreEvent::NoteError(error)),
                }
            }
            Command::WriteNote(write) => {
                match self
                    .store
                    .as_ref()
                    .ok_or("Note store unavailable".to_string())
                    .and_then(|store| store.write_note(&write))
                {
                    Ok(note) => {
                        self.emit(CoreEvent::NoteSaved {
                            note,
                            from_ui: true,
                        });
                        self.list_notes(String::new(), 100, 0);
                    }
                    Err(error) => self.emit(CoreEvent::NoteError(error)),
                }
            }
            Command::DeleteNote { id, revision } => {
                match self
                    .store
                    .as_ref()
                    .ok_or("Note store unavailable".to_string())
                    .and_then(|store| store.delete_note(&id, revision))
                {
                    Ok(()) => {
                        self.emit(CoreEvent::NoteDeleted(id));
                        self.list_notes(String::new(), 100, 0);
                    }
                    Err(error) => self.emit(CoreEvent::NoteError(error)),
                }
            }
            Command::ResolveNoteDelete {
                request_id,
                approved,
            } => self.resolve_note_delete(request_id, approved),
            Command::NewAgent {
                project,
                picker,
                provider,
            } => self.new_agent(project, picker, provider, None, vec![]),
            Command::NewAgentWithArgs {
                project,
                picker,
                provider,
                args,
            } => self.new_agent(project, picker, provider, None, args),
            Command::Customize {
                project,
                provider,
                request,
            } => {
                self.new_agent(project, false, provider, Some(request), vec![]);
            }
            Command::ReviewCustomization => match crate::customization::Draft::review(&self.path) {
                Ok(proposal) => self.emit(CoreEvent::CustomizationPreview(proposal)),
                Err(error) => self.emit(CoreEvent::ConfigError(error)),
            },
            Command::ApplyCustomization(proposal) => {
                match crate::customization::Draft::apply(&self.path, &proposal) {
                    Ok(config) => {
                        self.config = config;
                        self.emit(CoreEvent::Config(self.config.clone()));
                        self.sync_processes();
                        self.emit(CoreEvent::CustomizationApplied { undone: false });
                    }
                    Err(error) => self.emit(CoreEvent::ConfigError(error)),
                }
            }
            Command::UndoCustomization => match crate::customization::Draft::undo(&self.path) {
                Ok(config) => {
                    self.config = config;
                    self.emit(CoreEvent::Config(self.config.clone()));
                    self.sync_processes();
                    self.emit(CoreEvent::CustomizationApplied { undone: true });
                }
                Err(error) => self.emit(CoreEvent::ConfigError(error)),
            },
            Command::AgentInput { id, launch, enter } => self.agent_input(id, launch, Some(enter)),
            Command::AgentBell { id, launch } => self.agent_input(id, launch, None),
            Command::AgentTitle { id, launch, title } => {
                let completed = self.entries.get_mut(&id).and_then(|entry| {
                    if entry.info.launch != launch || entry.exited || self.removing.contains(&id) {
                        return None;
                    }
                    let runtime = entry.agent.as_mut()?;
                    runtime
                        .observe_title(&title)
                        .then(|| runtime.info.record.clone())
                });
                if let Some(record) = completed {
                    if let Some(store) = &self.store
                        && let Err(error) = store.save_agent(&record)
                    {
                        self.emit(CoreEvent::ConfigError(error));
                    }
                    self.track_codex_descendants(id);
                    self.arm_codex_scan();
                    self.changed(id);
                }
            }
            Command::AgentExitSummary {
                id,
                launch,
                session_id,
            } => self.agent_exit_summary(id, launch, session_id),
            Command::ForkAgent { parent, question } => self.fork_agent(parent, question),
            Command::ResumeAgent(id) => self.resume_agent(id, None),
            Command::ResumeAgentWithArgs(id, args) => self.resume_agent(id, Some(args)),
            Command::RemoveSession(id) => self.remove_session(id),
            Command::RemoveProject(project) => self.remove_project(project),
            Command::SaveLayout(mut layout) => {
                for tab in &mut layout.tabs {
                    if matches!(tab.kind, layout::Kind::Shell)
                        && let Some(entry) = self
                            .entries
                            .values()
                            .find(|entry| self.key(entry) == tab.key)
                    {
                        tab.cwd = entry
                            .session
                            .as_ref()
                            .and_then(|session| tervy_term::kill::cwd(session.owned.leader).ok())
                            .or_else(|| entry.cwd.clone());
                    }
                }
                self.pending_layout = Some(layout);
                self.layout_due = Some(self.clock.now() + Duration::from_millis(250));
            }
            Command::Restore => self.restore(),
            Command::Start(id) => self.start_process(id, true),
            Command::Stop(id) => self.stop(id, false, false),
            Command::StartAll(project) => {
                let ids: Vec<_> = self
                    .entries
                    .iter()
                    .filter(|(_, entry)| entry.info.project == project && entry.process.is_some())
                    .map(|(id, _)| *id)
                    .collect();
                for id in ids {
                    self.start_process(id, true);
                }
            }
            Command::StopAll(project) => {
                let ids: Vec<_> = self
                    .entries
                    .iter()
                    .filter(|(_, entry)| entry.info.project == project && entry.process.is_some())
                    .map(|(id, _)| *id)
                    .collect();
                for id in ids {
                    self.stop(id, false, false);
                }
            }
            Command::ProjectOpened(project) => {
                if self.opened.insert(project.clone()) && !self.recovery_pending {
                    self.autostart(&project);
                }
            }
            Command::ShowOrphans => {
                if let Some(store) = &self.store {
                    match store.survivors() {
                        Ok(orphans) => {
                            self.orphans = orphans;
                            if !self.orphans.is_empty() {
                                self.recovery_pending = true;
                                self.emit(CoreEvent::Orphans(self.orphans.clone()));
                            } else {
                                self.emit(CoreEvent::ConfigError(
                                    "No previous processes are still running".into(),
                                ));
                            }
                        }
                        Err(error) => self.emit(CoreEvent::ConfigError(error)),
                    }
                }
            }
            Command::ResolveOrphans { kill } => {
                self.recovery_pending = false;
                if kill {
                    self.capture_codex_orphan_jobs();
                    for orphan in &self.orphans {
                        if let Ok(members) = orphan.session.members() {
                            for member in members {
                                let _ = member.signal(libc::SIGTERM, orphan.session.leader.pid);
                            }
                        }
                    }
                    self.orphan_kill_at = Some(self.clock.now() + Duration::from_secs(3));
                    self.orphan_check_at = Some(self.clock.now());
                } else {
                    for project in self.opened.clone() {
                        self.autostart(&project);
                    }
                }
            }
            Command::ReloadConfig => self.load_config(),
            Command::AddProject(folder) => match config::append_project(&self.path, &folder) {
                Ok((config, id)) => {
                    self.config = config;
                    self.emit(CoreEvent::Config(self.config.clone()));
                    self.sync_processes();
                    self.emit(CoreEvent::ProjectAdded(id));
                }
                Err(error) => self.emit(CoreEvent::ConfigError(error)),
            },
            Command::AddProcess {
                project,
                name,
                command,
            } => match config::append_process(&self.path, &project, &name, &command) {
                Ok(config) => {
                    self.config = config;
                    self.emit(CoreEvent::Config(self.config.clone()));
                    self.sync_processes();
                    self.emit(CoreEvent::ProcessAdded(project));
                }
                Err(error) => self.emit(CoreEvent::ProcessAddFailed { project, error }),
            },
            Command::EditProcess {
                project,
                process,
                name,
                command,
                autostart,
            } => {
                match config::edit_process(
                    &self.path, &project, &process, &name, &command, autostart,
                ) {
                    Ok(config) => {
                        self.config = config;
                        self.emit(CoreEvent::Config(self.config.clone()));
                        self.sync_processes();
                        self.emit(CoreEvent::ProcessEdited { project, process });
                    }
                    Err(error) => self.emit(CoreEvent::ProcessAddFailed { project, error }),
                }
            }
            Command::NewShell { project, size } => self.new_shell(project, size, None),
            Command::NewTerminalPreset { project, name } => {
                let preset = self
                    .config
                    .projects
                    .iter()
                    .find(|p| p.id == project)
                    .and_then(|p| p.terminals.iter().find(|t| t.name == name))
                    .cloned();
                if let Some(preset) = preset {
                    self.new_shell(project, Dimensions::default(), Some(preset));
                } else {
                    self.emit(CoreEvent::ConfigError(
                        "Terminal preset is no longer configured".into(),
                    ));
                }
            }
            Command::Rename { id, name } => {
                let name: String = name
                    .trim()
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(100)
                    .collect();
                if !name.is_empty()
                    && !self.removing.contains(&id)
                    && let Some(entry) = self.entries.get_mut(&id)
                {
                    entry.info.name = name.clone();
                    let record = entry.agent.as_mut().map(|runtime| {
                        runtime.info.record.name = name;
                        runtime.info.record.clone()
                    });
                    if let (Some(store), Some(record)) = (&self.store, record)
                        && let Err(error) = store.save_agent(&record)
                    {
                        self.emit(CoreEvent::ConfigError(error));
                    }
                    self.changed(id);
                }
            }
            Command::Close { id, confirmed } => {
                if self
                    .entries
                    .get(&id)
                    .is_some_and(|entry| entry.process.is_some() || entry.agent.is_some())
                {
                    self.stop(id, false, false);
                    return;
                }
                if let Some(entry) = self.entries.get(&id)
                    && confirmed != Some(entry.info.launch)
                    && let Some(job) = entry
                        .session
                        .as_ref()
                        .and_then(TerminalSession::foreground_job)
                {
                    self.emit(CoreEvent::ConfirmClose {
                        id,
                        launch: entry.info.launch,
                        job,
                    });
                } else {
                    self.stop(id, true, false);
                }
            }
            Command::Restart(id) => {
                if self
                    .entries
                    .get(&id)
                    .is_some_and(|entry| entry.agent.is_some())
                {
                    self.resume_agent(id, None);
                    return;
                }
                if self.entries.get(&id).is_some_and(|entry| {
                    entry.process.is_some()
                        && entry.session.is_none()
                        && !entry.joining
                        && entry.exited
                }) {
                    self.start_process(id, true);
                } else {
                    self.stop(id, false, true);
                }
            }
            Command::Shutdown => {
                if self.shutdown_deadline.is_none() {
                    if let Some((_, stop)) = &self.meeting_stop {
                        let _ = stop.send(());
                    }
                    self.shutdown_deadline = Some(self.clock.now() + Duration::from_secs(15));
                    let ids: Vec<_> = self.entries.keys().copied().collect();
                    for id in ids {
                        self.stop(id, true, false);
                    }
                    self.emit(CoreEvent::ShutdownProgress {
                        remaining: self.entries.len(),
                    });
                }
            }
        }
    }
    fn list_notes(&self, query: String, limit: usize, offset: usize) {
        match self
            .store
            .as_ref()
            .ok_or("Note store unavailable".to_string())
            .and_then(|store| store.list_notes(&query, limit, offset))
        {
            Ok(items) => self.emit(CoreEvent::NotesListed {
                query,
                offset,
                items,
            }),
            Err(error) => self.emit(CoreEvent::NoteError(error)),
        }
    }

    fn list_skills(&self, query: String, limit: usize, offset: usize) {
        match skills::Catalog::current().list_with_counts(&query, limit, offset) {
            Ok((items, source_counts)) => self.emit(CoreEvent::SkillsListed {
                query,
                offset,
                items,
                source_counts,
            }),
            Err(error) => self.emit(CoreEvent::SkillError(error)),
        }
    }

    fn watch_skill_roots(&mut self) {
        let sender = self.sender.clone();
        let Ok(mut watcher) =
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                if result.is_ok() {
                    let _ = sender.send(Message::SkillsChanged);
                }
            })
        else {
            return;
        };
        let mut watched = false;
        for source in skills::Catalog::current().sources() {
            if source.path.is_dir()
                && watcher
                    .watch(&source.path, notify::RecursiveMode::Recursive)
                    .is_ok()
            {
                watched = true;
            }
        }
        if watched {
            self.skill_watcher = Some(watcher);
        }
    }

    fn list_meetings(&self) {
        match self
            .store
            .as_ref()
            .ok_or("Meeting store unavailable".to_string())
            .and_then(Store::meetings)
        {
            Ok(meetings) => self.emit(CoreEvent::MeetingsListed(meetings)),
            Err(error) => self.emit(CoreEvent::MeetingError(error)),
        }
    }

    fn recover_meetings(&mut self) {
        let Some(store) = &self.store else { return };
        let Ok(meetings) = store.meetings() else {
            return;
        };
        for mut meeting in meetings {
            if matches!(
                meeting.status,
                meetings::Status::Starting
                    | meetings::Status::Recording
                    | meetings::Status::Stopping
                    | meetings::Status::Transcribing
                    | meetings::Status::GeneratingNotes
            ) {
                meeting.status = meetings::Status::NeedsAttention;
                meeting.error =
                    Some("Interrupted. Retry processing if the audio file is present.".into());
                let _ = store.save_meeting(&mut meeting);
            }
        }
        self.list_meetings();
    }

    fn start_meeting(&mut self, notes_delivery: meetings::NotesDelivery) {
        if !meetings::supported_os() {
            self.emit(CoreEvent::MeetingError(
                "Experimental meeting recording requires macOS 26 or later".into(),
            ));
            return;
        }
        if self.meeting_stop.is_some() {
            self.emit(CoreEvent::MeetingError(
                "A meeting is already recording".into(),
            ));
            return;
        }
        let result = (|| {
            let helper = meetings::helper_path()?;
            let root = self
                .path
                .parent()
                .ok_or("Config folder unavailable")?
                .join("meetings");
            let mut meeting = meetings::Meeting::new(root);
            meeting.notes_delivery = notes_delivery;
            let audio = meeting
                .audio_path
                .clone()
                .ok_or("Recording path unavailable")?;
            let microphone = meeting
                .microphone_path
                .clone()
                .ok_or("Microphone path unavailable")?;
            let folder = audio.parent().ok_or("Recording folder unavailable")?;
            std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
            self.store
                .as_ref()
                .ok_or("Meeting store unavailable")?
                .save_meeting(&mut meeting)?;
            let id = meeting.id.clone();
            let sender = self.sender.clone();
            let stop = meetings::start_recording(
                audio,
                microphone,
                helper,
                notes_delivery,
                move |update| {
                    let _ = sender.send(Message::Meeting {
                        id: id.clone(),
                        update,
                    });
                },
            );
            self.meeting_stop = Some((meeting.id.clone(), stop));
            self.emit(CoreEvent::MeetingUpdated(meeting));
            Ok::<(), String>(())
        })();
        if let Err(error) = result {
            self.emit(CoreEvent::MeetingError(error));
        }
    }

    fn stop_meeting(&mut self) {
        let Some((id, stop)) = &self.meeting_stop else {
            return;
        };
        let id = id.clone();
        let _ = stop.send(());
        self.edit_meeting(id, |meeting| {
            if matches!(
                meeting.status,
                meetings::Status::Starting | meetings::Status::Recording
            ) {
                meeting.status = meetings::Status::Stopping;
            }
            Ok(())
        });
    }

    fn meeting_update(&mut self, id: String, update: meetings::Update) {
        let result = (|| {
            let store = self.store.as_ref().ok_or("Meeting store unavailable")?;
            let mut meeting = store.meeting(&id)?.ok_or("Meeting no longer exists")?;
            match update {
                meetings::Update::Recording if meeting.status != meetings::Status::Stopping => {
                    meeting.status = meetings::Status::Recording
                }
                meetings::Update::Recording => {}
                meetings::Update::Stopped(duration) => {
                    meeting.duration_secs = duration;
                    meeting.status = meetings::Status::Transcribing;
                    if meeting
                        .audio_path
                        .as_ref()
                        .is_some_and(|path| !path.is_file())
                    {
                        meeting.audio_path = None;
                    }
                    if meeting
                        .microphone_path
                        .as_ref()
                        .is_some_and(|path| !path.is_file())
                    {
                        meeting.microphone_path = None;
                    }
                    if self
                        .meeting_stop
                        .as_ref()
                        .is_some_and(|(active, _)| active == &id)
                    {
                        self.meeting_stop = None;
                    }
                }
                meetings::Update::Transcribing => meeting.status = meetings::Status::Transcribing,
                meetings::Update::Transcript(text) => meeting.transcript = text,
                meetings::Update::GeneratingNotes => {
                    meeting.status = meetings::Status::GeneratingNotes
                }
                meetings::Update::Notes(text) => {
                    meeting.notes = text;
                    meeting.status = meetings::Status::Ready;
                    meeting.error = None;
                }
                meetings::Update::Ready => {
                    meeting.status = meetings::Status::Ready;
                    meeting.error = None;
                }
                meetings::Update::Error(error) => {
                    meeting.status = meetings::Status::NeedsAttention;
                    meeting.error = Some(error);
                    if self
                        .meeting_stop
                        .as_ref()
                        .is_some_and(|(active, _)| active == &id)
                    {
                        self.meeting_stop = None;
                    }
                }
            }
            store.save_meeting(&mut meeting)?;
            self.emit(CoreEvent::MeetingUpdated(meeting));
            Ok::<(), String>(())
        })();
        if let Err(error) = result {
            self.emit(CoreEvent::MeetingError(error));
        }
    }

    fn retry_meeting(&mut self, id: String) {
        let result = (|| {
            let store = self.store.as_ref().ok_or("Meeting store unavailable")?;
            let mut meeting = store.meeting(&id)?.ok_or("Meeting no longer exists")?;
            if !matches!(
                meeting.status,
                meetings::Status::Ready | meetings::Status::NeedsAttention
            ) {
                return Err("Wait for the meeting to finish processing".into());
            }
            let audio = meeting
                .audio_path
                .clone()
                .or_else(|| {
                    meeting
                        .microphone_path
                        .as_ref()
                        .map(|path| path.with_file_name("system.caf"))
                })
                .ok_or("This meeting has no audio to process")?;
            let microphone = meeting
                .microphone_path
                .clone()
                .unwrap_or_else(|| audio.with_file_name("microphone.caf"));
            if !audio.is_file() && !microphone.is_file() {
                return Err("This meeting has no audio to process".into());
            }
            let helper = meetings::helper_path()?;
            meeting.status = meetings::Status::Transcribing;
            meeting.error = None;
            let notes_delivery = meeting.notes_delivery;
            store.save_meeting(&mut meeting)?;
            self.emit(CoreEvent::MeetingUpdated(meeting));
            let sender = self.sender.clone();
            meetings::retry(audio, microphone, helper, notes_delivery, move |update| {
                let _ = sender.send(Message::Meeting {
                    id: id.clone(),
                    update,
                });
            });
            Ok::<(), String>(())
        })();
        if let Err(error) = result {
            self.emit(CoreEvent::MeetingError(error));
        }
    }

    fn edit_meeting(
        &mut self,
        id: String,
        edit: impl FnOnce(&mut meetings::Meeting) -> Result<(), String>,
    ) {
        let result = (|| {
            let store = self.store.as_ref().ok_or("Meeting store unavailable")?;
            let mut meeting = store.meeting(&id)?.ok_or("Meeting no longer exists")?;
            edit(&mut meeting)?;
            store.save_meeting(&mut meeting)?;
            self.emit(CoreEvent::MeetingUpdated(meeting));
            Ok::<(), String>(())
        })();
        if let Err(error) = result {
            self.emit(CoreEvent::MeetingError(error));
        }
    }

    fn delete_meeting_audio(&mut self, id: String) {
        self.edit_meeting(id, |meeting| {
            if !matches!(
                meeting.status,
                meetings::Status::Ready | meetings::Status::NeedsAttention
            ) {
                return Err("Wait for processing to finish before deleting audio".into());
            }
            if let Some(path) = &meeting.audio_path
                && path.exists()
            {
                std::fs::remove_file(path).map_err(|e| e.to_string())?;
            }
            if let Some(path) = &meeting.microphone_path
                && path.exists()
            {
                std::fs::remove_file(path).map_err(|e| e.to_string())?;
            }
            meeting.audio_path = None;
            meeting.microphone_path = None;
            Ok(())
        });
    }

    fn open_meeting_audio(&self, id: String, microphone: bool) {
        let result = (|| {
            let meeting = self
                .store
                .as_ref()
                .ok_or("Meeting store unavailable")?
                .meeting(&id)?
                .ok_or("Meeting no longer exists")?;
            let path = (if microphone {
                meeting.microphone_path
            } else {
                meeting.audio_path
            })
            .filter(|path| path.is_file())
            .ok_or("This meeting has no audio for that source")?;
            std::process::Command::new("/usr/bin/open")
                .arg(path)
                .spawn()
                .map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        })();
        if let Err(error) = result {
            self.emit(CoreEvent::MeetingError(error));
        }
    }

    fn delete_meeting(&mut self, id: String) {
        let result = (|| {
            if self
                .meeting_stop
                .as_ref()
                .is_some_and(|(active, _)| active == &id)
            {
                return Err("Stop recording before deleting the meeting".into());
            }
            let store = self.store.as_ref().ok_or("Meeting store unavailable")?;
            let meeting = store.meeting(&id)?.ok_or("Meeting no longer exists")?;
            if !matches!(
                meeting.status,
                meetings::Status::Ready | meetings::Status::NeedsAttention
            ) {
                return Err("Wait for processing to finish before deleting the meeting".into());
            }
            let id = uuid::Uuid::parse_str(&id)
                .map_err(|e| e.to_string())?
                .to_string();
            let folder = self
                .path
                .parent()
                .ok_or("Config folder unavailable")?
                .join("meetings")
                .join(&id);
            if folder.is_dir() {
                std::fs::remove_dir_all(&folder).map_err(|e| e.to_string())?;
            }
            store.delete_meeting(&id)?;
            self.emit(CoreEvent::MeetingDeleted(id));
            Ok::<(), String>(())
        })();
        if let Err(error) = result {
            self.emit(CoreEvent::MeetingError(error));
        }
    }

    /// Resolve a process by config id or (case-insensitive) name, only within
    /// the caller's project and never the caller's own session.
    fn project_process(
        &self,
        project: &str,
        caller: SessionId,
        key: &str,
    ) -> Result<SessionId, String> {
        let candidates = || {
            self.entries.iter().filter(|(id, entry)| {
                **id != caller
                    && entry.process.is_some()
                    && entry.info.project == project
                    && !self.removing.contains(id)
            })
        };
        candidates()
            .find(|(_, entry)| entry.info.process.as_deref() == Some(key))
            .or_else(|| candidates().find(|(_, entry)| entry.info.name.eq_ignore_ascii_case(key)))
            .map(|(id, _)| *id)
            .ok_or_else(|| format!("No process '{key}' in this project; call list_processes"))
    }

    fn process_json(&self, id: SessionId) -> serde_json::Value {
        let entry = &self.entries[&id];
        let process = entry.process.as_ref().expect("process entry");
        let (status, detail) = match &process.state {
            SessionStatus::Stopped => ("stopped", None),
            SessionStatus::Starting => ("starting", None),
            SessionStatus::Running => ("running", None),
            SessionStatus::Stopping => ("stopping", None),
            SessionStatus::Exited { .. } => ("exited", None),
            SessionStatus::Failed(reason) => ("failed", Some(reason.clone())),
        };
        serde_json::json!({
            "id": entry.info.process,
            "name": entry.info.name,
            "command": process.spec.command,
            "status": status,
            "detail": detail,
            "last_exit_code": process.last_exit,
            "restart_scheduled": process.retry_at.is_some(),
            "pid": entry.info.pid,
            "config_changed_since_start": entry.info.config_changed,
        })
    }

    fn mcp_process(
        &mut self,
        operation: &mcp::Operation,
        agent_id: &str,
        agent_name: &str,
        primary: bool,
        caller: SessionId,
        project: &str,
    ) -> Result<serde_json::Value, String> {
        let (key, action) = match operation {
            mcp::Operation::ListProcesses => {
                let mut ids: Vec<_> = self
                    .entries
                    .iter()
                    .filter(|(id, entry)| {
                        entry.process.is_some()
                            && entry.info.project == project
                            && !self.removing.contains(id)
                    })
                    .map(|(id, _)| *id)
                    .collect();
                ids.sort_by_key(|id| self.entries[id].info.name.to_lowercase());
                let project_name = self
                    .config
                    .projects
                    .iter()
                    .find(|p| p.id == project)
                    .map_or(project, |p| p.name.as_str());
                return Ok(serde_json::json!({
                    "project": project_name,
                    "processes": ids.into_iter().map(|id| self.process_json(id)).collect::<Vec<_>>(),
                }));
            }
            mcp::Operation::ReadProcessOutput {
                process,
                lines,
                filter,
            } => {
                let id = self.project_process(project, caller, process)?;
                let entry = &self.entries[&id];
                let handle = entry
                    .session
                    .as_ref()
                    .map(|session| session.handle.clone())
                    .or_else(|| entry.history.clone());
                let tail = handle.map_or_else(Default::default, |handle| {
                    let term = handle.term.lock();
                    tervy_term::text::tail(
                        &term,
                        (*lines).min(mcp::MAX_OUTPUT_LINES),
                        mcp::MAX_OUTPUT_BYTES,
                        filter.as_deref(),
                    )
                });
                let mut result = self.process_json(id);
                result["lines"] = serde_json::json!(tail.lines);
                result["truncated"] = serde_json::json!(tail.truncated);
                if tail.scan_limited {
                    result["note"] = serde_json::json!(format!(
                        "Filter searched only the newest {} lines",
                        tervy_term::text::FILTER_SCAN_LINES
                    ));
                }
                result["filter"] = serde_json::json!(filter);
                return Ok(result);
            }
            mcp::Operation::StartProcess { process } => (process, "started"),
            mcp::Operation::RestartProcess { process } => (process, "restarted"),
            mcp::Operation::StopProcess { process } => (process, "stopped"),
            _ => return Err("Not a process operation".into()),
        };
        if !primary {
            return Err("Read-only agents cannot control processes".into());
        }
        let id = self.project_process(project, caller, key)?;
        if self.recovery_pending
            || self.orphan_check_at.is_some()
            || self.shutdown_deadline.is_some()
        {
            return Err(
                "Tervy is resolving previous sessions or shutting down; try again later".into(),
            );
        }
        let now = self.clock.now();
        let recent = self.process_actions.entry(agent_id.to_owned()).or_default();
        while recent
            .front()
            .is_some_and(|at| now.saturating_sub(*at) >= Duration::from_secs(60))
        {
            recent.pop_front();
        }
        if recent.len() >= PROCESS_ACTIONS_PER_MINUTE {
            return Err("Too many process actions; wait a minute".into());
        }
        recent.push_back(now);
        // Active includes a crashed process waiting for its scheduled retry:
        // stopping it must cancel the retry, and starting it is a no-op.
        let active = |actor: &Self| {
            let entry = &actor.entries[&id];
            let process = entry.process.as_ref().expect("process entry");
            entry.session.is_some()
                || process.retry_at.is_some()
                || matches!(
                    process.state,
                    SessionStatus::Starting | SessionStatus::Running | SessionStatus::Stopping
                )
        };
        let was_active = active(self);
        match action {
            "started" if was_active => {
                let mut result = self.process_json(id);
                result["note"] = serde_json::json!("Already running or starting; nothing changed");
                return Ok(result);
            }
            "stopped" if !was_active => {
                let mut result = self.process_json(id);
                result["note"] = serde_json::json!("Not running; nothing changed");
                return Ok(result);
            }
            "started" => self.command(Command::Start(id)),
            "restarted" => self.command(Command::Restart(id)),
            _ => self.command(Command::Stop(id)),
        }
        // A start can bail out (ledger unavailable, previous instance still
        // running) without moving; report that instead of a false success.
        let state = self.entries[&id]
            .process
            .as_ref()
            .map(|process| process.state.clone());
        let moved = match action {
            "stopped" => matches!(
                state,
                Some(SessionStatus::Stopping | SessionStatus::Stopped)
            ),
            _ => matches!(
                state,
                Some(SessionStatus::Starting | SessionStatus::Running | SessionStatus::Stopping)
            ),
        };
        if !moved {
            let detail = match state {
                Some(SessionStatus::Failed(reason)) => reason,
                _ => "Tervy could not change this process; see its row in Tervy".into(),
            };
            let verb = match action {
                "started" => "start",
                "restarted" => "restart",
                _ => "stop",
            };
            return Err(format!("Could not {verb} the process: {detail}"));
        }
        tracing::info!(agent = agent_name, process = %self.entries[&id].info.name, action, "agent controlled a process");
        self.emit(CoreEvent::AgentProcessAction {
            agent: agent_name.to_owned(),
            process: self.entries[&id].info.name.clone(),
            action,
        });
        let mut result = self.process_json(id);
        result["requested"] = serde_json::json!(action);
        Ok(result)
    }

    /// Timer tools act only on the calling agent's own session.
    fn mcp_timer(
        &mut self,
        operation: &mcp::Operation,
        agent_id: &str,
        agent_name: &str,
        caller: SessionId,
    ) -> Result<serde_json::Value, String> {
        let now = self.clock.now();
        let describe = |timer: &timers::Timer| {
            serde_json::json!({
                "id": timer.id,
                "message": timer.request.message,
                "when": timers::describe(timer, now),
                "set_by": timer.created_by,
            })
        };
        match operation {
            mcp::Operation::ListTimers => Ok(serde_json::Value::Array(
                self.scheduled
                    .for_session(caller)
                    .into_iter()
                    .map(describe)
                    .collect(),
            )),
            mcp::Operation::SetTimer { request } => {
                // Agents only see their own status, so their timers always
                // wait for a finished turn; that needs a reporting agent.
                if !self.tracks_idle(caller) {
                    return Err(
                        "Timers need an agent that reports when it is idle (Claude Code or Codex)"
                            .into(),
                    );
                }
                let recent = self.timer_sets.entry(agent_id.to_owned()).or_default();
                while recent
                    .front()
                    .is_some_and(|at| now.saturating_sub(*at) >= Duration::from_secs(3600))
                {
                    recent.pop_front();
                }
                if recent.len() >= AGENT_TIMERS_PER_HOUR {
                    return Err(format!(
                        "At most {AGENT_TIMERS_PER_HOUR} timers an hour; ask the user to set more"
                    ));
                }
                recent.push_back(now);
                let request = timers::Request {
                    when_idle: true,
                    ..request.clone()
                };
                let timer = self.set_timer(caller, agent_name, request)?;
                self.emit(CoreEvent::Notice(format!(
                    "{agent_name} set a timer on itself: “{}” {}. Cancel it in Cmd-P.",
                    short(&timer.request.message),
                    timers::describe(&timer, now)
                )));
                Ok(describe(&timer))
            }
            mcp::Operation::CancelTimer { id } => {
                if !self
                    .scheduled
                    .for_session(caller)
                    .iter()
                    .any(|timer| timer.id == *id)
                {
                    return Err(format!("No timer {id} on your session; call list_timers"));
                }
                self.scheduled.cancel(*id);
                self.timers_changed();
                Ok(serde_json::json!({ "cancelled": id }))
            }
            _ => Err("Not a timer operation".into()),
        }
    }

    fn timers_changed(&self) {
        let now = self.clock.now();
        let items = self
            .scheduled
            .all()
            .iter()
            .map(|timer| TimerInfo {
                id: timer.id,
                session: timer.session,
                created_by: timer.created_by.clone(),
                message: timer.request.message.clone(),
                due_in: timer.due.saturating_sub(now),
                waiting: timer.waiting,
                when_idle: timer.request.when_idle,
                every_minutes: timer.request.every_minutes,
            })
            .collect();
        self.emit(CoreEvent::TimersChanged(items));
    }

    /// Whether "when idle" can be honored: only agents that report turns.
    fn tracks_idle(&self, session: SessionId) -> bool {
        self.entries
            .get(&session)
            .and_then(|entry| entry.agent.as_ref())
            .is_some_and(|agent| agent.info.record.provider.tracks_sessions())
    }

    fn set_timer(
        &mut self,
        session: SessionId,
        created_by: &str,
        request: timers::Request,
    ) -> Result<timers::Timer, String> {
        if !self.entries.contains_key(&session) || self.removing.contains(&session) {
            return Err("That session is gone".into());
        }
        if request.when_idle && !self.tracks_idle(session) {
            return Err("“When idle” needs a Claude or Codex agent; use a delay instead".into());
        }
        let timer = self
            .scheduled
            .add(session, created_by, request, self.clock.now())?;
        self.timers_changed();
        Ok(timer)
    }

    fn drop_timers(&mut self, session: SessionId) {
        self.timer_enters.retain(|(_, id, _)| *id != session);
        if !self.scheduled.drop_session(session).is_empty() {
            self.timers_changed();
        }
    }

    /// Type due timers' text (Return follows separately), then send owed
    /// Returns.
    fn run_timers(&mut self) {
        let now = self.clock.now();
        // A guessed Codex idle stops being a guess once the status moves.
        self.guessed_idle.retain(|id| {
            self.entries
                .get(id)
                .and_then(|entry| entry.agent.as_ref())
                .is_some_and(|agent| agent.info.status == agent::Status::Idle)
        });
        let readiness: BTreeMap<SessionId, timers::Readiness> = self
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                let agent = entry.agent.as_ref()?;
                Some((
                    *id,
                    match agent.info.status {
                        agent::Status::NeedsApproval | agent::Status::Attention => {
                            timers::Readiness::Blocked
                        }
                        // A failed turn has ended: the agent waits for input.
                        agent::Status::Idle | agent::Status::TurnFailed
                            if !self.guessed_idle.contains(id) =>
                        {
                            timers::Readiness::Idle
                        }
                        _ => timers::Readiness::Busy,
                    },
                ))
            })
            .collect();
        let was_waiting = self.scheduled.all().iter().filter(|t| t.waiting).count();
        let fires = self.scheduled.take_due(now, |id| {
            readiness
                .get(&id)
                .copied()
                .unwrap_or(timers::Readiness::Idle)
        });
        let mut changed = !fires.is_empty()
            || self.scheduled.all().iter().filter(|t| t.waiting).count() != was_waiting;
        for fire in fires {
            let target = self.entries.get(&fire.session).and_then(|entry| {
                let session = entry.session.as_ref().filter(|_| !entry.exited)?;
                Some((
                    session.handle.clone(),
                    entry.info.launch,
                    entry.info.name.clone(),
                ))
            });
            let Some((handle, launch, name)) = target else {
                self.scheduled.drop_session(fire.session);
                changed = true;
                self.emit(CoreEvent::Notice(format!(
                    "Timer not sent: “{}”: the session is not running",
                    short(&fire.message)
                )));
                continue;
            };
            let mode = handle.mode();
            if fire.message.contains(['\n', '\r'])
                && !mode.contains(tervy_term::TermMode::BRACKETED_PASTE)
            {
                self.scheduled.cancel(fire.timer);
                self.emit(CoreEvent::Notice(format!(
                    "Timer not sent to {name}: it would run each line of a multi-line message"
                )));
                continue;
            }
            handle.write(tervy_term::keys::paste(&fire.message, mode));
            self.timer_enters
                .push((now + TIMER_ENTER_DELAY, fire.session, launch));
            tracing::info!(session = fire.session.0, by = %fire.created_by, "timer sent");
            self.emit(CoreEvent::Notice(format!(
                "Timer sent to {name}: “{}”",
                short(&fire.message)
            )));
        }
        let owed: Vec<_> = self
            .timer_enters
            .iter()
            .filter(|(due, _, _)| *due <= now)
            .copied()
            .collect();
        self.timer_enters.retain(|(due, _, _)| *due > now);
        for (_, id, launch) in owed {
            let handle = self.entries.get(&id).and_then(|entry| {
                (entry.info.launch == launch && !entry.exited)
                    .then(|| entry.session.as_ref().map(|s| s.handle.clone()))
                    .flatten()
            });
            if let Some(handle) = handle {
                handle.write(b"\r".to_vec());
                // As if typed: Codex infers its busy state from input.
                self.agent_input(id, launch, Some(true));
            }
        }
        if changed {
            self.timers_changed();
        }
    }

    fn todo_store(&self) -> Result<&Store, String> {
        self.store
            .as_ref()
            .ok_or("Library store unavailable".into())
    }
    fn list_templates(&self) {
        match self.todo_store().and_then(Store::list_templates) {
            Ok(items) => self.emit(CoreEvent::TemplatesListed(items)),
            Err(error) => self.emit(CoreEvent::TemplateError(error)),
        }
    }
    fn list_todos(&self, project: &str) {
        match self
            .todo_store()
            .and_then(|store| store.list_todos(project, None, ""))
        {
            Ok(items) => self.emit(CoreEvent::TodosListed {
                project: project.to_owned(),
                items,
            }),
            Err(error) => self.emit(CoreEvent::TodoError(error)),
        }
    }
    /// Publish a saved todo and the refreshed project list.
    fn todo_saved(&self, todo: todos::Todo, from_ui: bool) {
        let project = todo.project.clone();
        self.emit(CoreEvent::TodoSaved { todo, from_ui });
        self.list_todos(&project);
    }

    fn mcp_request(&mut self, request: mcp::Request) {
        let authorized = self.entries.iter().find_map(|(id, entry)| {
            let runtime = entry.agent.as_ref()?;
            (runtime.info.record.id == request.envelope.agent_id
                && entry.info.launch.0 == request.envelope.launch
                && runtime.token == request.envelope.token
                && entry.info.status == SessionStatus::Running
                && entry.stopping.is_none()
                && !entry.exited
                && !self.removing.contains(id))
            .then(|| {
                (
                    runtime.info.record.role.clone(),
                    runtime.info.record.name.clone(),
                    *id,
                    entry.info.project.clone(),
                )
            })
        });
        let Some((role, agent_name, caller, project)) = authorized else {
            let _ = request.reply.send(mcp::Reply {
                result: None,
                error: Some("Agent session is no longer authorized".into()),
            });
            return;
        };
        if matches!(
            request.envelope.operation,
            mcp::Operation::SetTimer { .. }
                | mcp::Operation::ListTimers
                | mcp::Operation::CancelTimer { .. }
        ) {
            let result = if role == agent::Role::Primary {
                self.mcp_timer(
                    &request.envelope.operation,
                    &request.envelope.agent_id,
                    &agent_name,
                    caller,
                )
            } else {
                Err("Read-only agents cannot set timers".into())
            };
            let _ = request.reply.send(match result {
                Ok(value) => mcp::Reply {
                    result: Some(value),
                    error: None,
                },
                Err(error) => mcp::Reply {
                    result: None,
                    error: Some(error),
                },
            });
            return;
        }
        if matches!(
            request.envelope.operation,
            mcp::Operation::ListProcesses
                | mcp::Operation::ReadProcessOutput { .. }
                | mcp::Operation::StartProcess { .. }
                | mcp::Operation::RestartProcess { .. }
                | mcp::Operation::StopProcess { .. }
        ) {
            let result = self.mcp_process(
                &request.envelope.operation,
                &request.envelope.agent_id,
                &agent_name,
                role == agent::Role::Primary,
                caller,
                &project,
            );
            let _ = request.reply.send(match result {
                Ok(value) => mcp::Reply {
                    result: Some(value),
                    error: None,
                },
                Err(error) => mcp::Reply {
                    result: None,
                    error: Some(error),
                },
            });
            return;
        }
        let write = matches!(
            request.envelope.operation,
            mcp::Operation::WriteSkill { .. }
                | mcp::Operation::WriteSkillFile { .. }
                | mcp::Operation::DeleteSkill { .. }
                | mcp::Operation::WriteNote { .. }
                | mcp::Operation::DeleteNote { .. }
                | mcp::Operation::EditMeeting { .. }
                | mcp::Operation::WriteTodo { .. }
                | mcp::Operation::CommentTodo { .. }
        );
        if write && role != agent::Role::Primary {
            let _ = request.reply.send(mcp::Reply {
                result: None,
                error: Some("Read-only agents cannot change library content".into()),
            });
            return;
        }
        if let mcp::Operation::DeleteSkill {
            ref id,
            ref revision,
        } = request.envelope.operation
        {
            let result = skills::Catalog::current().read(id).and_then(|skill| {
                if skill.summary.read_only || skill.summary.revision != *revision {
                    Err("Skill changed or is read-only".into())
                } else {
                    Ok(skill)
                }
            });
            match result {
                Ok(skill) => {
                    let request_id = self.next_library_delete;
                    self.next_library_delete += 1;
                    self.pending_skill_deletes.insert(
                        request_id,
                        (request, self.clock.now() + Duration::from_secs(90)),
                    );
                    self.emit(CoreEvent::SkillDeleteApproval {
                        request_id,
                        title: skill.summary.name,
                        agent: agent_name,
                    });
                }
                Err(error) => {
                    let _ = request.reply.send(mcp::Reply {
                        result: None,
                        error: Some(error),
                    });
                }
            }
            return;
        }
        let skill_result = match &request.envelope.operation {
            mcp::Operation::ListSkills { query, limit, offset } => Some(skills::Catalog::current().list(query, *limit, *offset)
                .and_then(|items| serde_json::to_value(items).map_err(|e| e.to_string()))),
            mcp::Operation::ReadSkill { id } => Some(skills::Catalog::current().read(id)
                .and_then(|skill| serde_json::to_value(skill).map_err(|e| e.to_string()))),
            mcp::Operation::ReadSkillFile { id, path } => Some(skills::Catalog::current().read_file(id, path)
                .map(|(content, revision)| serde_json::json!({"id":id,"path":path,"content":content,"revision":revision}))),
            mcp::Operation::WriteSkill { write } => Some(skills::Catalog::current().write(write)
                .and_then(|skill| {
                    self.watch_skill_roots();
                    self.emit(CoreEvent::SkillSaved { skill: skill.clone(), from_ui: false });
                    self.list_skills(String::new(), 100, 0);
                    serde_json::to_value(skill).map_err(|e| e.to_string())
                })),
            mcp::Operation::WriteSkillFile { write } => Some(skills::Catalog::current().write_file(write)
                .map(|revision| serde_json::json!({"id":write.id,"path":write.path,"revision":revision}))),
            _ => None,
        };
        if let Some(result) = skill_result {
            let _ = request.reply.send(match result {
                Ok(value) => mcp::Reply {
                    result: Some(value),
                    error: None,
                },
                Err(error) => mcp::Reply {
                    result: None,
                    error: Some(error),
                },
            });
            return;
        }
        let Some(store) = &self.store else {
            let _ = request.reply.send(mcp::Reply {
                result: None,
                error: Some("Library store unavailable".into()),
            });
            return;
        };
        if let mcp::Operation::DeleteNote { ref id, revision } = request.envelope.operation {
            let result = notes::validate_delete(id, revision)
                .and_then(|()| store.read_note(id)?.ok_or("Note not found".into()))
                .and_then(|note| {
                    if note.revision != revision {
                        Err("Note changed; reload before deleting".into())
                    } else {
                        Ok(note)
                    }
                });
            match result {
                Ok(note) => {
                    let request_id = self.next_library_delete;
                    self.next_library_delete += 1;
                    self.pending_note_deletes.insert(
                        request_id,
                        (request, self.clock.now() + Duration::from_secs(90)),
                    );
                    self.emit(CoreEvent::NoteDeleteApproval {
                        request_id,
                        title: note.title,
                        agent: agent_name,
                    });
                }
                Err(error) => {
                    let _ = request.reply.send(mcp::Reply {
                        result: None,
                        error: Some(error),
                    });
                }
            }
            return;
        }
        let result: Result<serde_json::Value, String> = match &request.envelope.operation {
            mcp::Operation::ListNotes {
                query,
                limit,
                offset,
            } => store
                .list_notes(query, *limit, *offset)
                .and_then(|items| serde_json::to_value(items).map_err(|e| e.to_string())),
            mcp::Operation::ReadNote { id } => store
                .read_note(id)
                .and_then(|note| note.ok_or("Note not found".into()))
                .and_then(|note| serde_json::to_value(note).map_err(|e| e.to_string())),
            mcp::Operation::WriteNote { write } => store.write_note(write).and_then(|note| {
                self.emit(CoreEvent::NoteSaved {
                    note: note.clone(),
                    from_ui: false,
                });
                serde_json::to_value(note).map_err(|e| e.to_string())
            }),
            mcp::Operation::ListMeetings {
                query,
                limit,
                offset,
            } => store.meetings().map(|meetings| {
                let query = query.trim().to_lowercase();
                let items: Vec<_> = meetings
                    .iter()
                    .filter(|meeting| {
                        query.is_empty()
                            || meeting.title.to_lowercase().contains(&query)
                            || meeting.notes.to_lowercase().contains(&query)
                    })
                    .skip((*offset).min(100_000))
                    .take((*limit).clamp(1, 100))
                    .map(mcp::meeting_summary)
                    .collect();
                serde_json::json!(items)
            }),
            mcp::Operation::ReadMeeting { id } => store
                .meeting(id)
                .and_then(|meeting| meeting.ok_or("Meeting not found".into()))
                .and_then(|meeting| {
                    if meeting.notes.len() > mcp::MAX_MCP_NOTES {
                        Err("Meeting notes exceed the MCP read limit of 128 KiB".into())
                    } else {
                        Ok(mcp::meeting_detail(&meeting))
                    }
                }),
            mcp::Operation::EditMeeting { edit } => edit.validate().and_then(|()| {
                let mut meeting = store
                    .meeting(&edit.id)?
                    .ok_or("Meeting not found".to_string())?;
                if meeting.revision != edit.expected_revision {
                    return Err("Meeting changed; read_meeting again before editing".into());
                }
                if edit.notes.is_some()
                    && !matches!(
                        meeting.status,
                        meetings::Status::Ready | meetings::Status::NeedsAttention
                    )
                {
                    return Err("Wait for meeting processing to finish before editing notes".into());
                }
                if let Some(title) = &edit.title {
                    meeting.title = title.trim().to_string();
                }
                if let Some(notes) = &edit.notes {
                    meeting.notes = notes.clone();
                }
                store.save_meeting(&mut meeting)?;
                self.emit(CoreEvent::MeetingUpdated(meeting.clone()));
                Ok(mcp::meeting_detail(&meeting))
            }),
            mcp::Operation::ListTemplates { query } => store.list_templates().map(|items| {
                let query = query.to_lowercase();
                serde_json::Value::Array(
                    items
                        .iter()
                        .filter(|t| t.visible_in(&project))
                        .filter(|t| {
                            query.is_empty()
                                || t.name.to_lowercase().contains(&query)
                                || t.body.to_lowercase().contains(&query)
                        })
                        .map(mcp::template_summary)
                        .collect(),
                )
            }),
            mcp::Operation::ReadTemplate { id } => store.read_template(id).and_then(|template| {
                template
                    .filter(|t| t.visible_in(&project))
                    .map(|t| mcp::template_detail(&t))
                    .ok_or_else(|| {
                        format!("No template {id} for this project; call list_templates")
                    })
            }),
            mcp::Operation::ListTodos {
                status,
                query,
                limit,
                offset,
            } => store.list_todos(&project, *status, query).map(|items| {
                let total = items.len();
                let page: Vec<_> = items.into_iter().skip(*offset).take(*limit).collect();
                let next = offset + page.len();
                serde_json::json!({
                    "total": total,
                    "todos": page,
                    "next_offset": (next < total).then_some(next),
                })
            }),
            mcp::Operation::ReadTodo { id } => store.read_todo(&project, id).and_then(|todo| {
                let todo =
                    todo.ok_or_else(|| format!("No todo {id} in this project; call list_todos"))?;
                Ok(mcp::todo_detail(&todo))
            }),
            mcp::Operation::WriteTodo { write } => store.write_todo(&project, write).map(|todo| {
                let ack = mcp::todo_ack(&todo);
                self.todo_saved(todo, false);
                ack
            }),
            mcp::Operation::CommentTodo { id, body } => store
                .comment_todo(&project, id, &agent_name, body)
                .map(|todo| {
                    let ack = mcp::todo_ack(&todo);
                    self.todo_saved(todo, false);
                    ack
                }),
            mcp::Operation::DeleteNote { .. } => unreachable!(),
            mcp::Operation::ListSkills { .. }
            | mcp::Operation::ReadSkill { .. }
            | mcp::Operation::ReadSkillFile { .. }
            | mcp::Operation::WriteSkill { .. }
            | mcp::Operation::WriteSkillFile { .. }
            | mcp::Operation::DeleteSkill { .. }
            | mcp::Operation::ListProcesses
            | mcp::Operation::ReadProcessOutput { .. }
            | mcp::Operation::StartProcess { .. }
            | mcp::Operation::RestartProcess { .. }
            | mcp::Operation::StopProcess { .. }
            | mcp::Operation::SetTimer { .. }
            | mcp::Operation::ListTimers
            | mcp::Operation::CancelTimer { .. } => unreachable!(),
        };
        if result.is_ok() && matches!(request.envelope.operation, mcp::Operation::WriteNote { .. })
        {
            self.list_notes(String::new(), 100, 0);
        }
        let _ = request.reply.send(match result {
            Ok(value) => mcp::Reply {
                result: Some(value),
                error: None,
            },
            Err(error) => mcp::Reply {
                result: None,
                error: Some(error),
            },
        });
    }

    fn resolve_note_delete(&mut self, request_id: u64, approved: bool) {
        let Some((request, _)) = self.pending_note_deletes.remove(&request_id) else {
            return;
        };
        if !approved {
            let _ = request.reply.send(mcp::Reply {
                result: None,
                error: Some("User cancelled note deletion".into()),
            });
            return;
        }
        let mcp::Operation::DeleteNote { id, revision } = request.envelope.operation else {
            return;
        };
        let result = self
            .store
            .as_ref()
            .ok_or("Note store unavailable".to_string())
            .and_then(|store| store.delete_note(&id, revision));
        if result.is_ok() {
            self.emit(CoreEvent::NoteDeleted(id.clone()));
            self.list_notes(String::new(), 100, 0);
        }
        let _ = request.reply.send(match result {
            Ok(()) => mcp::Reply {
                result: Some(serde_json::json!({"deleted":id})),
                error: None,
            },
            Err(error) => mcp::Reply {
                result: None,
                error: Some(error),
            },
        });
    }

    fn resolve_skill_delete(&mut self, request_id: u64, approved: bool) {
        let Some((request, _)) = self.pending_skill_deletes.remove(&request_id) else {
            return;
        };
        if !approved {
            let _ = request.reply.send(mcp::Reply {
                result: None,
                error: Some("User cancelled skill deletion".into()),
            });
            return;
        }
        let mcp::Operation::DeleteSkill { id, revision } = request.envelope.operation else {
            return;
        };
        let result = skills::Catalog::current().delete(&id, &revision);
        if result.is_ok() {
            self.emit(CoreEvent::SkillDeleted(id.clone()));
            self.list_skills(String::new(), 100, 0);
        }
        let _ = request.reply.send(match result {
            Ok(()) => mcp::Reply {
                result: Some(serde_json::json!({"deleted":id})),
                error: None,
            },
            Err(error) => mcp::Reply {
                result: None,
                error: Some(error),
            },
        });
    }

    /// Codex tool PTYs use their own SIDs. Capture live descendant sessions
    /// before killing the TUI, and journal each birth identity so a crash during
    /// escalation can recover it. No ancestry polling is needed while idle.
    fn track_codex_descendants(&mut self, id: SessionId) {
        let owner = self.owner(id);
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if !entry
            .agent
            .as_ref()
            .is_some_and(|runtime| runtime.info.record.provider == agent::Provider::Codex)
            || entry.stopping.as_ref().is_some_and(|plan| plan.stage > 0)
        {
            return;
        }
        let Some(session) = &mut entry.session else {
            return;
        };
        let discovered = match session.owned.descendant_sessions() {
            Ok(sessions) => sessions,
            Err(error) => {
                tracing::warn!(%error, "Cannot capture Codex child sessions");
                return;
            }
        };
        let mut error = None;
        // Also retry identities already held in memory: a prior SQLite error
        // must not silently prevent later crash-journal persistence.
        let mut identities = session.extra_sessions().to_vec();
        for owned in &discovered {
            if !identities.iter().any(|old| old.leader == owned.leader) {
                identities.push(*owned);
            }
        }
        for owned in identities {
            if let Some(store) = &self.store {
                match store.contains(owned) {
                    Ok(true) => {}
                    Ok(false) => {
                        if let Err(failure) = store.insert(owned, entry.info.launch.0, &owner) {
                            error = Some(failure);
                        }
                    }
                    Err(failure) => error = Some(failure),
                }
            }
        }
        session.track_sessions(discovered);
        if let Some(error) = error {
            self.emit(CoreEvent::ConfigError(error));
        }
    }
    fn codex_jobs_need_scan(&self) -> bool {
        self.entries.values().any(|entry| {
            entry.stopping.is_none()
                && entry.session.is_some()
                && entry.agent.as_ref().is_some_and(|runtime| {
                    runtime.info.record.provider == agent::Provider::Codex
                        && (runtime.decay_at.is_some()
                            || entry
                                .session
                                .as_ref()
                                .is_some_and(|session| !session.extra_sessions().is_empty()))
                })
        })
    }
    fn arm_codex_scan(&mut self) {
        if !self.codex_jobs_need_scan() {
            self.codex_scan_at = None;
        } else if self.codex_scan_at.is_none() {
            self.codex_scan_at = Some(self.clock.now() + Duration::from_secs(1));
        }
    }
    /// Best-effort crash journal while a Codex turn or background job is live.
    /// There is no scan deadline with idle agents and no tracked jobs. A process
    /// born and orphaned between scans remains an explicitly documented gap.
    fn scan_codex_jobs(&mut self, now: Duration) {
        if !self.codex_scan_at.is_some_and(|deadline| now >= deadline) {
            return;
        }
        let ids: Vec<_> =
            self.entries
                .iter()
                .filter(|(_, entry)| {
                    entry.stopping.is_none()
                        && entry.session.is_some()
                        && entry.agent.as_ref().is_some_and(|runtime| {
                            runtime.info.record.provider == agent::Provider::Codex
                                && (runtime.decay_at.is_some()
                                    || entry.session.as_ref().is_some_and(|session| {
                                        !session.extra_sessions().is_empty()
                                    }))
                        })
                })
                .map(|(id, _)| *id)
                .collect();
        let mut prune_error = None;
        for id in ids {
            self.track_codex_descendants(id);
            let session = self.entries.get_mut(&id).unwrap().session.as_mut().unwrap();
            let expired: Vec<_> = session
                .extra_sessions()
                .iter()
                .copied()
                .filter(|owned| owned.members().is_ok_and(|members| members.is_empty()))
                .collect();
            for owned in expired {
                if let Some(store) = &self.store
                    && let Err(error) = store.remove(owned)
                {
                    prune_error = Some(error);
                    continue;
                }
                session.forget_session(owned.leader);
            }
        }
        if let Some(error) = prune_error {
            self.emit(CoreEvent::ConfigError(error));
        }
        self.codex_scan_at = self
            .codex_jobs_need_scan()
            .then_some(now + Duration::from_secs(1));
    }
    fn stop(&mut self, id: SessionId, close: bool, restart: bool) {
        if self.entries.contains_key(&id) {
            self.track_codex_descendants(id);
        }
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.close |= close;
            entry.restart = restart && !entry.close;
            entry
                .stopping
                .get_or_insert_with(|| StopPlan::new(self.clock.now()));
            entry.info.status = SessionStatus::Stopping;
            if let Some(process) = &mut entry.process {
                process.stop();
                let plan = StopPlan::for_process(self.clock.now(), &process.spec);
                // Repeated clicks never extend an already-running stop deadline.
                if entry.stopping.as_ref().is_some_and(|stop| stop.stage == 0) {
                    entry.stopping = Some(plan);
                }
            }
            if entry.agent.is_some() && entry.stopping.as_ref().is_some_and(|stop| stop.stage == 0)
            {
                entry.stopping = Some(StopPlan::for_agent(self.clock.now()));
            }
            self.changed(id);
        }
    }
    fn spawn(&mut self, id: SessionId) {
        if self.probe.is_none() && self.store.is_none() {
            let entry = self.entries.get_mut(&id).expect("registered spawn");
            let error =
                "Session ledger unavailable; restart Tervy after repairing state.db".to_string();
            entry.info.status = SessionStatus::Failed(error.clone());
            entry.exited = true;
            entry.drained = true;
            if let Some(runtime) = &mut entry.agent {
                runtime.exited();
            }
            if let Some(process) = &mut entry.process {
                process.fail(error);
            }
            self.changed(id);
            return;
        }
        let entry = self.entries.get_mut(&id).expect("registered before spawn");
        let Some(project) = self
            .config
            .projects
            .iter()
            .find(|project| project.id == entry.info.project)
        else {
            entry.info.status = SessionStatus::Failed("Project was removed from config".into());
            if let Some(runtime) = &mut entry.agent {
                runtime.exited();
            }
            if let Some(process) = &mut entry.process {
                process.fail("Project was removed from config".into());
            }
            entry.exited = true;
            entry.drained = true;
            entry.stopping = None;
            self.changed(id);
            return;
        };
        let project = project.clone();
        let process_spec = if entry.process.is_some() {
            entry.desired.clone()
        } else {
            None
        };
        if entry.process.is_some() && process_spec.is_none() {
            entry.info.status = SessionStatus::Failed("Process was removed from config".into());
            if let Some(process) = &mut entry.process {
                process.fail("Process was removed from config".into());
            }
            entry.exited = true;
            entry.drained = true;
            self.changed(id);
            return;
        }
        if let (Some(process), Some(spec)) = (&mut entry.process, &process_spec) {
            entry.info.name = spec.name.clone();
            process.spec = spec.clone();
        }
        entry.info.config_changed = false;
        let history = if entry.process.is_some() {
            entry.history.clone()
        } else {
            None
        };
        let separator = entry
            .process
            .as_ref()
            .map(|process| {
                format!(
                    "── restarted after exit {} ──",
                    process
                        .last_exit
                        .map_or_else(|| "signal / stop".into(), |code| code.to_string())
                )
            })
            .unwrap_or_default();
        let cwd = entry.cwd.clone().unwrap_or_else(|| project.path.clone());
        entry.cwd = Some(cwd.clone());
        let agent_launch = entry.agent.as_ref().map(|runtime| {
            (
                runtime.info.record.clone(),
                runtime.request.clone(),
                runtime.token.clone(),
            )
        });
        let socket = self.hooks.as_ref().map(|server| server.path.clone());
        let size = entry.size;
        let lines = self.config.settings.scrollback_lines;
        let launch = LaunchId(self.next_launch);
        self.next_launch += 1;
        entry.info.pid = None;
        entry.info.launch = launch;
        entry.info.status = SessionStatus::Starting;
        entry.drained = false;
        entry.exited = false;
        entry.stopping = None;
        entry.restart = false;
        self.changed(id);
        let sender = self.sender.clone();
        let probe = self.probe.clone();
        let result_sender = sender.clone();
        let helper = self.helper.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("tervy-spawn".into())
            .spawn(move || {
                let environment = ShellEnvironment::shared();
                let mut warning = environment.warning.clone();
                let mut spawn_started = None;
                let result = (|| {
                    let (program, args) = probe_command(
                        if probe.as_deref() == Some("many") {
                            Some(if id.0 == crate::perf::noisy_count() as u64 + 1 {
                                "echo"
                            } else {
                                "yes"
                            })
                        } else {
                            probe.as_deref()
                        },
                        &environment,
                    )?;
                    let helper = if let Some(helper) = &helper {
                        helper.clone()
                    } else {
                        std::env::current_exe().map_err(|e| e.to_string())?
                    };
                    let mut spec = if let Some((record, request, token)) = &agent_launch {
                        let context = agent::Context {
                            record,
                            request,
                            launch: launch.0,
                            token,
                            socket: socket.as_deref().ok_or(
                                "Hook server unavailable; refusing untracked agent launch",
                            )?,
                            helper: &helper,
                            lines,
                        };
                        match record.provider {
                            agent::Provider::Claude => {
                                agent::ClaudeProvider.build_launch(&context, &environment)?
                            }
                            agent::Provider::Codex => {
                                crate::codex::CodexProvider.build_launch(&context, &environment)?
                            }
                            provider => agent::InteractiveProvider(provider)
                                .build_launch(&context, &environment)?,
                        }
                    } else if let Some(process_spec) = &process_spec {
                        process::launch(&project, process_spec, &environment, lines)
                    } else {
                        SpawnSpec {
                            program,
                            args,
                            cwd,
                            env: environment.variables.clone(),
                            scrollback_lines: lines,
                        }
                    };
                    if let Some((record, _, _)) = &agent_launch
                        && let Some(version) =
                            agent::version_warning(record.provider, &spec.program, &environment)
                    {
                        warning = Some(warning.take().map_or_else(
                            || version.clone(),
                            |warning| format!("{warning}\n{version}"),
                        ));
                    }
                    let env = &mut spec.env;
                    env.insert("TERVY_SESSION_ID".into(), id.0.to_string());
                    env.insert("TERVY_LAUNCH_ID".into(), launch.0.to_string());
                    spawn_started = probe.as_ref().map(|_| Instant::now());
                    TerminalSession::spawn_reusing(
                        spec,
                        size,
                        Some(Box::new(move |signal| {
                            let _ = sender.send(Message::Lifecycle { id, launch, signal });
                        })),
                        history,
                        &separator,
                    )
                    .map_err(|error| error.to_string())
                })();
                if probe.is_some()
                    && let Ok((session, _)) = &result
                {
                    eprintln!(
                        "tervy-owned sid={} started_us={}",
                        session.pid, session.owned.leader.started_us
                    );
                }
                let _ = result_sender.send(Message::Spawned {
                    id,
                    launch,
                    result: Box::new(result),
                    warning,
                    spawn_started,
                });
            })
        {
            self.message(Message::Spawned {
                id,
                launch,
                result: Box::new(Err(error.to_string())),
                warning: None,
                spawn_started: None,
            });
        }
    }
    fn key(&self, entry: &Entry) -> String {
        if let Some(runtime) = &entry.agent {
            format!("agent:{}", runtime.info.record.id)
        } else if let Some(process) = &entry.info.process {
            format!("process:{}/{}", entry.info.project, process)
        } else {
            format!("shell:{}", entry.info.id.0)
        }
    }
    fn flush_layout(&mut self) {
        self.layout_due = None;
        if let Some(layout) = self.pending_layout.take()
            && let Some(store) = &self.store
            && let Err(error) = store.save_layout(&layout)
        {
            self.emit(CoreEvent::ConfigError(error));
        }
    }
    fn agent_entry(&mut self, record: agent::Record, request: agent::Request) -> SessionId {
        let id = SessionId(self.next_id);
        self.next_id += 1;
        let runtime = agent::Runtime::new(record, request);
        self.entries.insert(
            id,
            Entry {
                info: SessionInfo {
                    agent: Some(runtime.info.clone()),
                    process: None,
                    config_changed: false,
                    pid: None,
                    id,
                    launch: LaunchId(0),
                    project: runtime.info.record.project.clone(),
                    name: runtime.info.record.name.clone(),
                    status: SessionStatus::Exited { code: None },
                },
                cwd: Some(runtime.info.record.cwd.clone()),
                agent: Some(runtime),
                process: None,
                desired: None,
                history: None,
                joining: false,
                session: None,
                size: Dimensions::default(),
                stopping: None,
                close: false,
                restart: false,
                drained: true,
                exited: true,
            },
        );
        id
    }
    fn remove_session(&mut self, id: SessionId) {
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        let children: Vec<_> = entry
            .agent
            .as_ref()
            .map(|runtime| &runtime.info.record.id)
            .map(|parent| {
                self.entries
                    .iter()
                    .filter(|(_, entry)| {
                        entry
                            .agent
                            .as_ref()
                            .is_some_and(|agent| agent.info.record.parent.as_ref() == Some(parent))
                    })
                    .map(|(id, _)| *id)
                    .collect()
            })
            .unwrap_or_default();
        let result = if let Some(runtime) = &entry.agent {
            self.store
                .as_ref()
                .ok_or("Agent store unavailable".into())
                .and_then(|store| store.delete_agent(&runtime.info.record.id))
        } else if let Some(process) = &entry.info.process {
            config::remove(&self.path, &entry.info.project, Some(process)).map(|config| {
                self.config = config;
                self.emit(CoreEvent::Config(self.config.clone()));
                self.sync_processes();
            })
        } else {
            Ok(())
        };
        if let Err(error) = result {
            self.emit(CoreEvent::ConfigError(error));
            return;
        }
        for child in children {
            self.removing.insert(child);
            self.stop(child, true, false);
        }
        self.removing.insert(id);
        self.stop(id, true, false);
    }
    fn remove_project(&mut self, project: String) {
        let config = match config::remove(&self.path, &project, None) {
            Ok(config) => config,
            Err(error) => {
                self.emit(CoreEvent::ConfigError(error));
                return;
            }
        };
        self.config = config;
        // Exclude late hooks before deleting records, so they cannot resurrect
        // a removed conversation while its PTY is shutting down.
        let ids: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.info.project == project)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.removing.insert(*id);
        }
        if let Some(store) = &self.store
            && let Err(error) = store.delete_project_agents(&project)
        {
            self.emit(CoreEvent::ConfigError(error));
        }
        self.emit(CoreEvent::Config(self.config.clone()));
        self.sync_processes();
        for id in ids {
            self.stop(id, true, false);
        }
        self.emit(CoreEvent::ProjectRemoved(project));
    }
    fn new_shell(
        &mut self,
        project: String,
        size: Dimensions,
        preset: Option<config::TerminalSpec>,
    ) {
        if !self.config.projects.iter().any(|item| item.id == project) {
            self.emit(CoreEvent::ConfigError(
                "Choose an existing project before opening a terminal".into(),
            ));
            return;
        }
        let id = SessionId(self.next_id);
        self.next_id += 1;
        self.entries.insert(
            id,
            Entry {
                agent: None,
                cwd: preset.as_ref().and_then(|p| p.cwd.clone()),
                process: None,
                desired: None,
                history: None,
                joining: false,
                info: SessionInfo {
                    agent: None,
                    process: None,
                    config_changed: false,
                    pid: None,
                    id,
                    launch: LaunchId(0),
                    project,
                    name: preset
                        .map(|p| p.name)
                        .unwrap_or_else(|| format!("Terminal {}", id.0)),
                    status: SessionStatus::Starting,
                },
                session: None,
                size,
                stopping: None,
                close: false,
                restart: false,
                drained: false,
                exited: false,
            },
        );
        self.spawn(id);
    }
    fn new_agent(
        &mut self,
        project: String,
        picker: bool,
        provider: agent::Provider,
        customization: Option<String>,
        launch_args: Vec<String>,
    ) {
        if !provider.tracks_sessions() && (picker || customization.is_some()) {
            self.emit(CoreEvent::ConfigError(
                "This agent supports interactive launch and restart only".into(),
            ));
            return;
        }
        if self.recovery_pending || self.orphan_check_at.is_some() {
            self.emit(CoreEvent::ConfigError(
                "Resolve previous sessions before launching an agent".into(),
            ));
            return;
        }
        let Some(project) = self
            .config
            .projects
            .iter()
            .find(|candidate| candidate.id == project)
        else {
            return;
        };
        let customization = match customization {
            Some(request) => match crate::customization::Draft::prepare(&self.path, &request) {
                Ok(draft) => Some(draft),
                Err(error) => {
                    self.emit(CoreEvent::ConfigError(error));
                    return;
                }
            },
            None => None,
        };
        let record = agent::Record {
            id: uuid::Uuid::new_v4().to_string(),
            project: project.id.clone(),
            name: if customization.is_some() {
                format!("Customize Tervy · {}", provider.label())
            } else if picker {
                format!("{} · choose session", provider.label())
            } else {
                provider.label().into()
            },
            cwd: customization
                .as_ref()
                .map(|(cwd, _)| cwd.clone())
                .unwrap_or_else(|| project.path.clone()),
            role: agent::Role::Primary,
            provider,
            launch_args,
            parent: None,
            snapshot_at: None,
            session_id: (!picker && provider == agent::Provider::Claude)
                .then(|| uuid::Uuid::new_v4().to_string()),
        };
        if let Err(error) = agent::launch_args(&record) {
            self.emit(CoreEvent::ConfigError(error));
            return;
        }
        let result = self
            .store
            .as_ref()
            .ok_or("Agent store unavailable".into())
            .and_then(|store| store.save_agent(&record));
        if let Err(error) = result {
            self.emit(CoreEvent::ConfigError(error));
            return;
        }
        let id = self.agent_entry(
            record,
            if let Some((_, prompt)) = customization {
                agent::Request::Prompt(prompt)
            } else if picker {
                agent::Request::ResumePicker
            } else {
                agent::Request::New
            },
        );
        self.spawn(id);
    }
    fn fork_agent(&mut self, parent: SessionId, question: String) {
        let question = question.trim();
        if question.is_empty() || question.len() > 8192 || question.contains(['\n', '\r']) {
            self.emit(CoreEvent::ConfigError(
                "Enter a one-line question (up to 8 KiB)".into(),
            ));
            return;
        }
        if self.recovery_pending
            || self.orphan_check_at.is_some()
            || self.removing.contains(&parent)
        {
            self.emit(CoreEvent::ConfigError(
                "Resolve previous sessions before asking a question".into(),
            ));
            return;
        }
        let Some(entry) = self.entries.get(&parent) else {
            return;
        };
        let Some(parent) = entry.agent.as_ref() else {
            self.emit(CoreEvent::ConfigError(
                "Select a running agent to ask a question".into(),
            ));
            return;
        };
        let record = &parent.info.record;
        if !record.provider.tracks_sessions() {
            self.emit(CoreEvent::ConfigError(
                "Side conversations are available for Claude and Codex agents".into(),
            ));
            return;
        }
        if record.role != agent::Role::Primary
            || entry.info.status != SessionStatus::Running
            || parent.info.status == agent::Status::Launching
        {
            self.emit(CoreEvent::ConfigError(
                "Questions need a running primary agent".into(),
            ));
            return;
        }
        let Some(parent_session_id) = record.session_id.clone() else {
            self.emit(CoreEvent::ConfigError(
                "The agent has not reported a session ID yet".into(),
            ));
            return;
        };
        let record = agent::Record {
            id: uuid::Uuid::new_v4().to_string(),
            project: record.project.clone(),
            name: question.chars().take(48).collect(),
            cwd: record.cwd.clone(),
            role: agent::Role::Side,
            provider: record.provider,
            launch_args: vec![],
            session_id: None,
            parent: Some(record.id.clone()),
            snapshot_at: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64,
            ),
        };
        // Persist the role before starting any worker. Resume can only recover
        // this role; neither a UI action nor a launch request can upgrade it.
        if let Err(error) = self
            .store
            .as_ref()
            .ok_or("Agent store unavailable".into())
            .and_then(|store| store.save_agent(&record))
        {
            self.emit(CoreEvent::ConfigError(error));
            return;
        }
        let id = self.agent_entry(
            record,
            agent::Request::Fork {
                parent_session_id,
                question: question.into(),
            },
        );
        self.spawn(id);
    }
    fn resume_agent(&mut self, id: SessionId, args: Option<Vec<String>>) {
        if self.removing.contains(&id) {
            return;
        }
        if self.recovery_pending || self.orphan_check_at.is_some() {
            self.emit(CoreEvent::ConfigError(
                "Resolve previous sessions before resuming an agent".into(),
            ));
            return;
        }
        if let Some(runtime) = self.entries.get(&id).and_then(|entry| entry.agent.as_ref()) {
            let owner = format!("agent:{}", runtime.info.record.id);
            if self.orphans.iter().any(|orphan| {
                orphan.owner == owner
                    && !orphan
                        .session
                        .members()
                        .is_ok_and(|members| members.is_empty())
            }) {
                self.emit(CoreEvent::ConfigError(
                    "Previous agent instance is still running; recover it before resuming".into(),
                ));
                return;
            }
        }
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let Some(runtime) = &mut entry.agent else {
            return;
        };
        if entry.session.is_some() || entry.joining || !entry.exited {
            self.emit(CoreEvent::ConfigError(
                "Stop the agent before resuming this conversation".into(),
            ));
            return;
        }
        if let Some(args) = args {
            if runtime.info.record.role != agent::Role::Primary {
                self.emit(CoreEvent::ConfigError(
                    "Side conversation launch arguments cannot be customized".into(),
                ));
                return;
            }
            let mut record = runtime.info.record.clone();
            record.launch_args = args;
            let result = agent::launch_args(&record).and_then(|_| {
                self.store
                    .as_ref()
                    .ok_or("Agent store unavailable".into())
                    .and_then(|store| store.save_agent(&record))
            });
            if let Err(error) = result {
                self.emit(CoreEvent::ConfigError(error));
                return;
            }
            runtime.info.record = record;
        }
        runtime.request = if !runtime.info.record.provider.tracks_sessions() {
            agent::Request::New
        } else if runtime.info.record.session_id.is_some() {
            agent::Request::Resume
        } else {
            agent::Request::ResumePicker
        };
        runtime.launching();
        entry.close = false;
        self.spawn(id);
    }
    fn agent_input(&mut self, id: SessionId, launch: LaunchId, enter: Option<bool>) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if entry.info.launch != launch || entry.exited || self.removing.contains(&id) {
            return;
        }
        let Some(runtime) = &mut entry.agent else {
            return;
        };
        let previous = runtime.info.status.clone();
        match enter {
            Some(enter) => runtime.input(enter, self.clock.now()),
            None => runtime.bell(),
        }
        if previous != runtime.info.status {
            self.changed(id);
        }
        self.arm_codex_scan();
    }
    fn agent_exit_summary(&mut self, id: SessionId, launch: LaunchId, session_id: String) {
        if uuid::Uuid::parse_str(&session_id).is_err() || self.removing.contains(&id) {
            return;
        }
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let Some(runtime) = &mut entry.agent else {
            return;
        };
        if entry.info.launch != launch
            || runtime.info.record.provider != agent::Provider::Codex
            || runtime.info.record.session_id.is_some()
        {
            return;
        }
        if let agent::Request::Fork {
            parent_session_id, ..
        } = &runtime.request
            && *parent_session_id == session_id
        {
            return;
        }
        runtime.info.record.session_id = Some(session_id);
        if let Some(store) = &self.store
            && let Err(error) = store.save_agent(&runtime.info.record)
        {
            self.emit(CoreEvent::ConfigError(error));
        }
        self.changed(id);
    }
    fn decay_agents(&mut self) {
        let now = self.clock.now();
        if self.skills_due.is_some_and(|deadline| now >= deadline) {
            self.skills_due = None;
            self.emit(CoreEvent::SkillsChanged);
        }
        let mut changed = vec![];
        for (id, entry) in &mut self.entries {
            let Some(runtime) = &mut entry.agent else {
                continue;
            };
            if !runtime.decay_at.is_some_and(|deadline| now >= deadline) {
                continue;
            }
            let age = entry
                .session
                .as_ref()
                .map(|session| session.handle.output_age())
                .unwrap_or(Duration::from_secs(600));
            let remaining = Duration::from_secs(600).saturating_sub(age);
            if remaining.is_zero() {
                let previous = runtime.info.status.clone();
                runtime.expire_inferred();
                if previous != runtime.info.status {
                    // An expired guess is not a finished turn.
                    self.notifier.borrow_mut().quiet_next(*id);
                    self.guessed_idle.insert(*id);
                    changed.push(*id);
                }
            } else {
                runtime.decay_at = Some(now + remaining);
            }
        }
        for id in changed {
            self.changed(id);
        }
    }
    fn hook_messages(&mut self) {
        let messages: Vec<_> = self
            .hooks
            .as_ref()
            .map(|server| server.events.try_iter().collect())
            .unwrap_or_default();
        for event in messages {
            self.hook(event);
        }
    }
    fn hook(&mut self, event: ipc::HookEvent) {
        let Some(id) = self
            .entries
            .iter()
            .find(|(_, entry)| {
                entry
                    .agent
                    .as_ref()
                    .is_some_and(|runtime| runtime.info.record.id == event.agent_id)
            })
            .map(|(id, _)| *id)
        else {
            return;
        };
        if self.removing.contains(&id) {
            return;
        }
        let entry = self.entries.get_mut(&id).expect("registered agent");
        let runtime = entry.agent.as_mut().expect("agent identity");
        if entry.info.launch.0 != event.launch || runtime.token != event.token || entry.exited {
            return;
        }
        let now = self.clock.now();
        if now.saturating_sub(runtime.rate_window) >= Duration::from_secs(1) {
            runtime.rate_window = now;
            runtime.rate_count = 0;
        }
        runtime.rate_count += 1;
        if runtime.rate_count > 100 {
            return;
        }
        if let agent::Request::Fork {
            parent_session_id, ..
        } = &runtime.request
            && runtime.info.record.session_id.is_none()
            && (event.event == "SessionStart" || event.event == "agent-turn-complete")
            && (event.session_id.is_none()
                || (runtime.info.record.provider == agent::Provider::Claude
                    && event.source.as_deref() != Some("fork"))
                || event.session_id.as_ref() == Some(parent_session_id))
        {
            self.emit(CoreEvent::ConfigError(
                "The CLI did not report a distinct fork identity; stopping the side conversation"
                    .into(),
            ));
            self.stop(id, false, false);
            return;
        }
        let previous = runtime.info.record.session_id.clone();
        runtime.apply(&event);
        let capture_jobs = runtime.info.record.provider == agent::Provider::Codex
            && event.event == "agent-turn-complete"
            && event.session_id.is_some()
            && event.session_id == runtime.info.record.session_id;
        let record =
            (previous != runtime.info.record.session_id).then(|| runtime.info.record.clone());
        if let (Some(store), Some(record)) = (&self.store, record)
            && let Err(error) = store.save_agent(&record)
        {
            self.emit(CoreEvent::ConfigError(error));
        }
        if capture_jobs {
            self.track_codex_descendants(id);
        }
        self.arm_codex_scan();
        self.changed(id);
    }
    fn restore(&mut self) {
        if self.restored || self.probe.is_some() {
            return;
        }
        self.restored = true;
        let Some(store) = &self.store else {
            self.emit(CoreEvent::Restored {
                saved: false,
                layout: layout::Layout::default(),
                keys: BTreeMap::new(),
            });
            return;
        };
        let records = store.agents();
        let layout = store.layout();
        let (Ok(records), Ok(layout)) = (records, layout) else {
            self.emit(CoreEvent::ConfigError(
                "Could not restore saved layout or agents".into(),
            ));
            self.emit(CoreEvent::Restored {
                saved: false,
                layout: layout::Layout::default(),
                keys: BTreeMap::new(),
            });
            return;
        };
        let saved = layout.is_some();
        let mut layout = layout.unwrap_or_default();
        for record in records {
            if !self.config.projects.iter().any(|p| p.id == record.project) {
                continue;
            }
            let id = self.agent_entry(record, agent::Request::Resume);
            self.entries
                .get_mut(&id)
                .unwrap()
                .agent
                .as_mut()
                .unwrap()
                .exited();
            self.changed(id);
        }
        let mut keys: BTreeMap<_, _> = self
            .entries
            .iter()
            .map(|(id, entry)| (self.key(entry), *id))
            .collect();
        for tab in &mut layout.tabs {
            if !matches!(tab.kind, layout::Kind::Shell) {
                continue;
            }
            if !self
                .config
                .projects
                .iter()
                .any(|project| project.id == tab.project)
            {
                continue;
            }
            let id = SessionId(self.next_id);
            self.next_id += 1;
            self.entries.insert(
                id,
                Entry {
                    info: SessionInfo {
                        agent: None,
                        process: None,
                        config_changed: false,
                        pid: None,
                        id,
                        launch: LaunchId(0),
                        project: tab.project.clone(),
                        name: tab.name.clone(),
                        status: SessionStatus::Starting,
                    },
                    cwd: tab
                        .cwd
                        .clone()
                        .filter(|path| path.is_absolute() && path.is_dir()),
                    agent: None,
                    process: None,
                    desired: None,
                    history: None,
                    joining: false,
                    session: None,
                    size: Dimensions::default(),
                    stopping: None,
                    close: false,
                    restart: false,
                    drained: false,
                    exited: false,
                },
            );
            keys.insert(tab.key.clone(), id);
            self.spawn(id);
            // Layout keys in this event retain their old values; the UI maps
            // selection to the newly allocated IDs, then saves fresh keys.
        }
        self.emit(CoreEvent::Restored {
            saved,
            layout,
            keys,
        });
    }
    fn owner(&self, id: SessionId) -> String {
        let entry = &self.entries[&id];
        let info = &entry.info;
        if let Some(runtime) = &entry.agent {
            return format!("agent:{}", runtime.info.record.id);
        }
        info.process.as_ref().map_or_else(
            || format!("shell:{}:{}", info.project, id.0),
            |process| format!("process:{}/{}", info.project, process),
        )
    }
    fn sync_processes(&mut self) {
        let configured: Vec<_> = self
            .config
            .projects
            .iter()
            .flat_map(|project| {
                project
                    .processes
                    .iter()
                    .map(|spec| (project.id.clone(), spec.clone()))
            })
            .collect();
        for entry in self.entries.values_mut() {
            if let Some(runtime) = &entry.process {
                entry.desired = configured
                    .iter()
                    .find(|(project, spec)| {
                        project == &entry.info.project
                            && Some(&spec.id) == entry.info.process.as_ref()
                    })
                    .map(|(_, spec)| spec.clone());
                entry.info.config_changed = entry.desired.as_ref() != Some(&runtime.spec);
                if let Some(desired) = &entry.desired {
                    entry.info.name = desired.name.clone();
                }
            }
        }
        for (project, spec) in configured {
            if self.entries.values().any(|entry| {
                entry.info.project == project && entry.info.process.as_ref() == Some(&spec.id)
            }) {
                continue;
            }
            let id = SessionId(self.next_id);
            self.next_id += 1;
            self.entries.insert(
                id,
                Entry {
                    agent: None,
                    cwd: None,
                    info: SessionInfo {
                        agent: None,
                        id,
                        launch: LaunchId(0),
                        pid: None,
                        project,
                        name: spec.name.clone(),
                        process: Some(spec.id.clone()),
                        config_changed: false,
                        status: SessionStatus::Stopped,
                    },
                    process: Some(process::Runtime::new(spec.clone())),
                    desired: Some(spec),
                    history: None,
                    joining: false,
                    session: None,
                    size: Dimensions::default(),
                    stopping: None,
                    close: false,
                    restart: false,
                    drained: true,
                    exited: true,
                },
            );
        }
        for id in self.entries.keys().copied().collect::<Vec<_>>() {
            if self.entries[&id].process.is_some() {
                self.changed(id);
            }
        }
    }
    fn start_process(&mut self, id: SessionId, manual: bool) {
        if self.recovery_pending
            || self.orphan_check_at.is_some()
            || self.shutdown_deadline.is_some()
        {
            self.emit(CoreEvent::ConfigError(
                "Resolve previous sessions before starting processes".into(),
            ));
            return;
        }
        let owner = if self.entries.contains_key(&id) {
            self.owner(id)
        } else {
            return;
        };
        if self.orphans.iter().any(|orphan| {
            orphan.owner == owner
                && !orphan
                    .session
                    .members()
                    .is_ok_and(|members| members.is_empty())
        }) {
            self.emit(CoreEvent::ConfigError("Previous instance is still running; use Recover Previous Sessions to stop it first".into()));
            if let Some(runtime) = self
                .entries
                .get_mut(&id)
                .and_then(|entry| entry.process.as_mut())
            {
                runtime.retry_at = None;
            }
            return;
        }
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        if entry.session.is_some() || entry.joining || entry.stopping.is_some() || !entry.exited {
            return;
        }
        if entry.desired.is_none() {
            if let Some(runtime) = &mut entry.process {
                runtime.retry_at = None;
            }
            self.emit(CoreEvent::ConfigError(
                "Process is no longer configured".into(),
            ));
            return;
        }
        let Some(runtime) = entry.process.as_mut() else {
            return;
        };
        runtime.start(manual);
        self.spawn(id);
    }
    fn autostart(&mut self, project: &str) {
        let ids: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.info.project == project
                    && entry.desired.as_ref().is_some_and(|spec| spec.autostart)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.start_process(id, true);
        }
    }
    fn complete_stop(&mut self, id: SessionId) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        entry.stopping = None;
        entry.info.pid = None;
        if entry.agent.is_some() && matches!(entry.info.status, SessionStatus::Stopping) {
            entry.info.status = SessionStatus::Stopped;
        }
        if entry.close {
            self.removing.remove(&id);
            self.entries.remove(&id);
            self.notifier.borrow_mut().forget(id);
            self.drop_timers(id);
            self.emit(CoreEvent::SessionClosed(id));
        } else if entry.restart {
            if let Some(runtime) = &mut entry.process {
                runtime.start(true);
            }
            self.spawn(id);
        } else {
            self.changed(id);
        }
        if self.shutdown_deadline.is_some() {
            self.emit(CoreEvent::ShutdownProgress {
                remaining: self.entries.len(),
            });
        }
    }
    fn capture_codex_orphan_jobs(&mut self) {
        let Some(store) = &self.store else {
            return;
        };
        let agents = match store.agents() {
            Ok(agents) => agents,
            Err(error) => {
                self.emit(CoreEvent::ConfigError(error));
                return;
            }
        };
        let owners: BTreeSet<_> = agents
            .iter()
            .filter(|agent| agent.provider == agent::Provider::Codex)
            .map(|agent| format!("agent:{}", agent.id))
            .collect();
        let mut extra = vec![];
        for orphan in &self.orphans {
            if !owners.contains(&orphan.owner) {
                continue;
            }
            let Ok(sessions) = orphan.session.descendant_sessions() else {
                continue;
            };
            for session in sessions {
                if self
                    .orphans
                    .iter()
                    .chain(extra.iter())
                    .any(|old: &Orphan| old.session.leader == session.leader)
                {
                    continue;
                }
                if let Err(error) = store.insert(session, 0, &orphan.owner) {
                    self.emit(CoreEvent::ConfigError(error));
                    return;
                }
                let members = session.members().map_or(0, |members| members.len());
                extra.push(Orphan {
                    session,
                    owner: orphan.owner.clone(),
                    members,
                });
            }
        }
        self.orphans.extend(extra);
    }
    fn recover_orphans(&mut self, now: Duration) {
        if !self.orphan_check_at.is_some_and(|due| now >= due) {
            return;
        }
        self.orphan_check_at = Some(now + Duration::from_millis(100));
        let kill = self.orphan_kill_at.is_some_and(|due| now >= due);
        let mut remaining = vec![];
        for orphan in self.orphans.drain(..) {
            match orphan.session.members() {
                Ok(members) if members.is_empty() => {
                    if let Some(store) = &self.store {
                        let _ = store.remove(orphan.session);
                    }
                }
                Ok(members) => {
                    if kill {
                        for member in members {
                            let _ = member.signal(libc::SIGKILL, orphan.session.leader.pid);
                        }
                    }
                    remaining.push(orphan);
                }
                Err(_) => remaining.push(orphan),
            }
        }
        self.orphans = remaining;
        if self.orphans.is_empty() {
            self.orphan_check_at = None;
            self.orphan_kill_at = None;
            for project in self.opened.clone() {
                self.autostart(&project);
            }
        }
    }
    fn timers(&mut self) {
        let due = self.notifier.borrow_mut().take_due(self.clock.now());
        for notice in due {
            self.emit(CoreEvent::Notify(notice));
        }
        self.run_timers();
        self.decay_agents();
        let now = self.clock.now();
        let expired: Vec<_> = self
            .pending_note_deletes
            .iter()
            .filter(|(_, (_, due))| *due <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some((request, _)) = self.pending_note_deletes.remove(&id) {
                let _ = request.reply.send(mcp::Reply {
                    result: None,
                    error: Some("Note deletion confirmation timed out".into()),
                });
            }
        }
        let expired: Vec<_> = self
            .pending_skill_deletes
            .iter()
            .filter(|(_, (_, due))| *due <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some((request, _)) = self.pending_skill_deletes.remove(&id) {
                let _ = request.reply.send(mcp::Reply {
                    result: None,
                    error: Some("Skill deletion timed out".into()),
                });
            }
        }
        self.scan_codex_jobs(now);
        if self.layout_due.is_some_and(|deadline| now >= deadline) {
            self.flush_layout();
        }
        if self.config_due.is_some_and(|deadline| now >= deadline) {
            self.config_due = None;
            self.load_config();
        }
        self.recover_orphans(now);
        let retries: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry
                    .process
                    .as_ref()
                    .is_some_and(|process| process.retry_due(now))
                    && !self.recovery_pending
                    && self.orphan_check_at.is_none()
                    && self.shutdown_deadline.is_none()
                    && entry.session.is_none()
                    && !entry.joining
                    && entry.stopping.is_none()
            })
            .map(|(id, _)| *id)
            .collect();
        for id in retries {
            self.start_process(id, false);
        }
        let ids: Vec<_> = self
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                entry
                    .stopping
                    .as_ref()
                    .filter(|stop| now >= stop.next_check)
                    .map(|_| *id)
            })
            .collect();
        for id in ids {
            self.track_codex_descendants(id);
            let entry = self.entries.get_mut(&id).expect("scheduled session");
            let stop = entry.stopping.as_mut().expect("scheduled stop");
            stop.next_check = now + Duration::from_millis(100);
            if entry.joining {
                continue;
            }
            let empty = if let Some(session) = &entry.session {
                if let Some(signal) = stop.due_signal(now) {
                    let _ = session.signal(signal);
                }
                session.sessions_empty().is_ok_and(|empty| empty) && entry.drained
            } else {
                entry.exited
            };
            if !empty {
                continue;
            }
            if let Some(session) = entry.session.take() {
                let owned = session.owned_sessions();
                let launch = entry.info.launch;
                entry.joining = true;
                if let Some(store) = &self.store {
                    for session in owned {
                        if let Err(error) = store.remove(session) {
                            self.emit(CoreEvent::ConfigError(error));
                        }
                    }
                }
                let sender = self.sender.clone();
                // Joining may perform OS work; keep the actor responsive too.
                std::thread::spawn(move || {
                    let result = session.finish().map_err(|error| error.to_string());
                    let _ = sender.send(Message::Reaped { id, launch, result });
                });
            } else {
                if let Some(process) = &mut entry.process {
                    process.cleaned(now);
                }
                self.complete_stop(id);
            }
        }
    }
}

/// The start of a message, for one-line notices.
fn short(message: &str) -> String {
    let line = message.lines().next().unwrap_or_default();
    let mut text: String = line.chars().take(60).collect();
    if text.len() < message.len() {
        text.push('…');
    }
    text
}

// Opt-in M1/M2 measurement programs share the production spawn/lifecycle path.
fn probe_command(
    probe: Option<&str>,
    environment: &ShellEnvironment,
) -> Result<(String, Vec<String>), String> {
    Ok(match probe {
        Some("scrollback") => ("/usr/bin/python3".into(), vec!["-u".into(), "-c".into(), "import os,signal; data=(b'x'*99+b'\\r\\n' )*5300;\nwhile data:\n n=os.write(1,data); data=data[n:]\nwhile True: signal.pause()".into()]),
        Some("yes") => ("/usr/bin/yes".into(), vec![]),
        Some("echo") => ("/usr/bin/python3".into(), vec!["-u".into(), "-c".into(), "import os,tty; tty.setraw(0); os.write(1,b'READY\\r\\n');\nwhile True:\n data=os.read(0,4096)\n if not data: break\n os.write(1,data)".into()]),
        Some("flood") => ("/bin/zsh".into(), vec!["-c".into(), "cat /private/tmp/tervy-perf-flood.txt; printf '\\nFLOOD_DONE\\n'; read -r line; printf 'ECHO:%s\\n' \"$line\"; sleep 5".into()]),
        Some("seq") => ("/bin/zsh".into(), vec!["-c".into(), "seq 1 2000000; printf '\\nSEQ_DONE\\n'; sleep 5".into()]),
        Some(agent @ ("claude" | "codex")) => {
            let path = environment.variables.get("PATH").into_iter().flat_map(|path| std::env::split_paths(path)).map(|dir| dir.join(agent)).find(|path| path.is_file()).ok_or_else(|| format!("{agent} not on PATH"))?;
            (path.to_string_lossy().into_owned(), if agent == "codex" { vec!["--no-daemon".into()] } else { vec![] })
        }
        _ => (environment.shell.clone(), vec!["-l".into()]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    struct FakeClock(Duration);
    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            self.0
        }
    }
    #[test]
    fn mcp_process_tools_are_scoped_rate_limited_and_read_only_for_sides() {
        let (sender, _) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(PathBuf::new(), None, sender, events);
        actor.config = config::parse(
            "[[projects]]\nid='p'\nname='Shop'\npath='/tmp'\n[[projects.processes]]\nid='web'\nname='Web'\ncommand='npm run dev'\n[[projects.processes]]\nid='horizon'\nname='Horizon'\ncommand='php artisan horizon'\n[[projects]]\nid='q'\nname='Other'\npath='/tmp'\n[[projects.processes]]\nid='secret'\nname='Secret'\ncommand='sleep 1'",
            &PathBuf::from("/tmp"),
        )
        .unwrap();
        actor.sync_processes();
        let agent = |actor: &mut Actor, role| {
            let record = agent::Record {
                id: uuid::Uuid::new_v4().to_string(),
                project: "p".into(),
                name: "Claude".into(),
                cwd: PathBuf::from("/tmp"),
                role,
                launch_args: vec![],
                provider: agent::Provider::Claude,
                session_id: None,
                parent: None,
                snapshot_at: None,
            };
            let id = actor.agent_entry(record.clone(), agent::Request::New);
            let entry = actor.entries.get_mut(&id).unwrap();
            entry.info.launch = LaunchId(3);
            entry.info.status = SessionStatus::Running;
            entry.exited = false;
            (record.id, entry.agent.as_ref().unwrap().token.clone())
        };
        let primary = agent(&mut actor, agent::Role::Primary);
        let side = agent(&mut actor, agent::Role::Side);
        while receiver.try_recv().is_ok() {}
        let call = |actor: &mut Actor, who: &(String, String), operation| {
            let (reply, receive) = mpsc::sync_channel(1);
            actor.mcp_request(mcp::Request {
                envelope: mcp::Envelope {
                    agent_id: who.0.clone(),
                    launch: 3,
                    token: who.1.clone(),
                    operation,
                },
                reply,
            });
            receive.try_recv().unwrap()
        };
        let listed = call(&mut actor, &primary, mcp::Operation::ListProcesses)
            .result
            .unwrap();
        assert_eq!(listed["project"], "Shop");
        let names: Vec<_> = listed["processes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["horizon", "web"], "own project only, by name");
        assert_eq!(listed["processes"][0]["status"], "stopped");
        assert_eq!(listed["processes"][0]["command"], "php artisan horizon");
        // Other projects' processes are invisible, by id or name.
        for key in ["secret", "Secret", "nope"] {
            let error = call(
                &mut actor,
                &primary,
                mcp::Operation::ReadProcessOutput {
                    process: key.into(),
                    lines: 10,
                    filter: None,
                },
            )
            .error
            .unwrap();
            assert!(error.contains("No process"), "{error}");
        }
        // Names match case-insensitively; a never-started process has no output.
        let output = call(
            &mut actor,
            &side,
            mcp::Operation::ReadProcessOutput {
                process: "HORIZON".into(),
                lines: 10,
                filter: Some("error".into()),
            },
        )
        .result
        .unwrap();
        assert_eq!(output["id"], "horizon");
        assert_eq!(output["lines"], serde_json::json!([]));
        // Side conversations may read but not control.
        let error = call(
            &mut actor,
            &side,
            mcp::Operation::StopProcess {
                process: "web".into(),
            },
        )
        .error
        .unwrap();
        assert!(error.contains("Read-only"), "{error}");
        // Stopping a stopped process is a no-op, but still rate limited.
        for _ in 0..PROCESS_ACTIONS_PER_MINUTE {
            let reply = call(
                &mut actor,
                &primary,
                mcp::Operation::StopProcess {
                    process: "web".into(),
                },
            )
            .result
            .unwrap();
            assert_eq!(reply["note"], "Not running; nothing changed");
        }
        let error = call(
            &mut actor,
            &primary,
            mcp::Operation::StopProcess {
                process: "web".into(),
            },
        )
        .error
        .unwrap();
        assert!(error.contains("Too many"), "{error}");
        actor.clock = Box::new(FakeClock(Duration::from_secs(61)));
        // Without a session ledger the start fails in place: an error, no
        // "started" claim and no notice.
        let error = call(
            &mut actor,
            &primary,
            mcp::Operation::StartProcess {
                process: "web".into(),
            },
        )
        .error
        .unwrap();
        assert!(
            error.starts_with("Could not start the process: Session ledger unavailable"),
            "{error}"
        );
        actor.recovery_pending = true;
        let error = call(
            &mut actor,
            &primary,
            mcp::Operation::StartProcess {
                process: "web".into(),
            },
        )
        .error
        .unwrap();
        assert!(error.contains("try again later"), "{error}");
        // No-ops and refusals never raise the user-facing notice.
        while let Ok(event) = receiver.try_recv() {
            assert!(!matches!(event, CoreEvent::AgentProcessAction { .. }));
        }
    }
    /// Real PTY: an agent starts a process, reads its output, restarts and
    /// stops it, and each action raises the app notice.
    #[test]
    fn mcp_process_control_drives_a_real_process() {
        let folder = std::env::temp_dir().join(format!("tervy-mcp-proc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let (sender, messages) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(folder.join("config.toml"), None, sender, events);
        actor.store = Some(Store::open(&folder.join("state.db")).unwrap());
        actor.config = config::parse(
            &format!(
                "[[projects]]\nid='p'\nname='Shop'\npath={:?}\n[[projects.processes]]\nid='web'\nname='Web'\ncommand=\"printf 'boot ok\\\\nERROR one\\\\n'; sleep 30\"\nstop_timeout_secs=1\n",
                folder.to_string_lossy()
            ),
            &folder,
        )
        .unwrap();
        actor.sync_processes();
        let record = agent::Record {
            id: uuid::Uuid::new_v4().to_string(),
            project: "p".into(),
            name: "Claude".into(),
            cwd: folder.clone(),
            role: agent::Role::Primary,
            launch_args: vec![],
            provider: agent::Provider::Claude,
            session_id: None,
            parent: None,
            snapshot_at: None,
        };
        let id = actor.agent_entry(record.clone(), agent::Request::New);
        let entry = actor.entries.get_mut(&id).unwrap();
        entry.info.launch = LaunchId(3);
        entry.info.status = SessionStatus::Running;
        entry.exited = false;
        let token = entry.agent.as_ref().unwrap().token.clone();
        let call = |actor: &mut Actor, operation| {
            let (reply, receive) = mpsc::sync_channel(1);
            actor.mcp_request(mcp::Request {
                envelope: mcp::Envelope {
                    agent_id: record.id.clone(),
                    launch: 3,
                    token: token.clone(),
                    operation,
                },
                reply,
            });
            let reply = receive.try_recv().unwrap();
            assert!(reply.error.is_none(), "{:?}", reply.error);
            reply.result.unwrap()
        };
        // Pump worker messages and timers until `done` holds.
        let pump = |actor: &mut Actor, done: &dyn Fn(&mut Actor) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !done(actor) {
                assert!(std::time::Instant::now() < deadline, "timed out");
                if let Ok(message) = messages.recv_timeout(Duration::from_millis(20)) {
                    actor.message(message);
                }
                actor.timers();
            }
        };
        let read = |actor: &mut Actor| {
            call(
                actor,
                mcp::Operation::ReadProcessOutput {
                    process: "web".into(),
                    lines: 50,
                    filter: None,
                },
            )
        };
        let status = |actor: &mut Actor| {
            call(actor, mcp::Operation::ListProcesses)["processes"][0]["status"].clone()
        };
        assert_eq!(
            call(
                &mut actor,
                mcp::Operation::StartProcess {
                    process: "web".into()
                }
            )["requested"],
            "started"
        );
        pump(&mut actor, &|actor| {
            read(actor)["lines"]
                .as_array()
                .is_some_and(|lines| lines.iter().any(|l| l == "ERROR one"))
        });
        assert_eq!(status(&mut actor), "running");
        let filtered = call(
            &mut actor,
            mcp::Operation::ReadProcessOutput {
                process: "web".into(),
                lines: 50,
                filter: Some("error".into()),
            },
        );
        assert_eq!(filtered["lines"], serde_json::json!(["ERROR one"]));
        call(
            &mut actor,
            mcp::Operation::RestartProcess {
                process: "web".into(),
            },
        );
        pump(&mut actor, &|actor| {
            read(actor)["lines"].as_array().is_some_and(|lines| {
                lines.iter().filter(|l| *l == "boot ok").count() == 2
                    && lines
                        .iter()
                        .any(|l| l.as_str().is_some_and(|l| l.contains("restarted after")))
            })
        });
        call(
            &mut actor,
            mcp::Operation::StopProcess {
                process: "web".into(),
            },
        );
        pump(&mut actor, &|actor| status(actor) == "stopped");
        // Output survives the stop for post-mortem reads.
        assert!(
            read(&mut actor)["lines"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l == "ERROR one")
        );
        let mut actions = vec![];
        while let Ok(event) = receiver.try_recv() {
            if let CoreEvent::AgentProcessAction {
                agent,
                process,
                action,
            } = event
            {
                actions.push(format!("{agent} {action} {process}"));
            }
        }
        assert_eq!(
            actions,
            [
                "Claude started Web",
                "Claude restarted Web",
                "Claude stopped Web"
            ]
        );
        drop(actor);
        let _ = std::fs::remove_dir_all(folder);
    }
    #[test]
    fn agent_timers_never_answer_prompts_wait_for_real_idle_and_are_limited() {
        let (sender, _) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(PathBuf::new(), None, sender, events);
        actor.clock = Box::new(FakeClock(Duration::from_secs(1000)));
        let agent = |actor: &mut Actor, provider| {
            let record = agent::Record {
                id: uuid::Uuid::new_v4().to_string(),
                project: "p".into(),
                name: "Agent".into(),
                cwd: PathBuf::from("/tmp"),
                role: agent::Role::Primary,
                launch_args: vec![],
                provider,
                session_id: None,
                parent: None,
                snapshot_at: None,
            };
            let id = actor.agent_entry(record.clone(), agent::Request::New);
            let entry = actor.entries.get_mut(&id).unwrap();
            entry.info.launch = LaunchId(4);
            entry.info.status = SessionStatus::Running;
            entry.exited = false;
            (record.id, entry.agent.as_ref().unwrap().token.clone(), id)
        };
        let call = |actor: &mut Actor, who: &(String, String, SessionId), operation| {
            let (reply, receive) = mpsc::sync_channel(1);
            actor.mcp_request(mcp::Request {
                envelope: mcp::Envelope {
                    agent_id: who.0.clone(),
                    launch: 4,
                    token: who.1.clone(),
                    operation,
                },
                reply,
            });
            receive.try_recv().unwrap()
        };
        let set = |delay| mcp::Operation::SetTimer {
            request: timers::Request {
                message: "continue".into(),
                delay_minutes: delay,
                when_idle: false,
                every_minutes: None,
            },
        };
        let gemini = agent(&mut actor, agent::Provider::Gemini);
        assert!(
            call(&mut actor, &gemini, set(0))
                .error
                .unwrap()
                .contains("reports when it is idle")
        );
        let codex = agent(&mut actor, agent::Provider::Codex);
        let timer = call(&mut actor, &codex, set(0)).result.unwrap();
        assert!(
            actor.scheduled.all()[0].request.when_idle,
            "agent timers always wait for idle"
        );
        let status = |actor: &mut Actor, status| {
            actor
                .entries
                .get_mut(&codex.2)
                .unwrap()
                .agent
                .as_mut()
                .unwrap()
                .info
                .status = status;
        };
        // A plain user timer too: approval and attention prompts hold both.
        actor.command(Command::SetTimer {
            session: codex.2,
            request: timers::Request {
                message: "user".into(),
                delay_minutes: 0,
                when_idle: false,
                every_minutes: None,
            },
        });
        for blocking in [agent::Status::NeedsApproval, agent::Status::Attention] {
            status(&mut actor, blocking);
            actor.timers();
            assert_eq!(
                actor.scheduled.all().len(),
                2,
                "nothing sent while the agent asks"
            );
            assert!(actor.scheduled.all().iter().all(|t| t.waiting));
            actor.clock = Box::new(FakeClock(actor.clock.now() + timers::IDLE_RECHECK));
        }
        // This fixture has no PTY, so a sent timer would drop the session's
        // timers; keep only the agent's for the idle checks.
        let user = actor
            .scheduled
            .all()
            .iter()
            .find(|t| t.request.message == "user")
            .unwrap()
            .id;
        actor.scheduled.cancel(user);
        // Codex's inactivity guess is not a finished turn.
        status(&mut actor, agent::Status::Idle);
        actor.guessed_idle.insert(codex.2);
        actor.timers();
        assert_eq!(actor.scheduled.all().len(), 1);
        assert_eq!(actor.scheduled.all()[0].id, timer["id"].as_u64().unwrap());
        assert!(
            actor.scheduled.all()[0].waiting,
            "guessed idle holds the agent's timer"
        );
        // A real Idle (status moved, then came back) releases it.
        status(&mut actor, agent::Status::ActiveInferred);
        actor.timers();
        status(&mut actor, agent::Status::Idle);
        actor.clock = Box::new(FakeClock(actor.clock.now() + timers::IDLE_RECHECK));
        actor.timers();
        assert!(actor.scheduled.all().is_empty());
        while receiver.try_recv().is_ok() {}
        // Rate limit: AGENT_TIMERS_PER_HOUR sets, then refused for an hour.
        let claude = agent(&mut actor, agent::Provider::Claude);
        for _ in 0..AGENT_TIMERS_PER_HOUR {
            assert!(call(&mut actor, &claude, set(60)).error.is_none());
            let id = actor.scheduled.all().last().unwrap().id;
            actor.scheduled.cancel(id);
        }
        assert!(
            call(&mut actor, &claude, set(60))
                .error
                .unwrap()
                .contains("timers an hour")
        );
        actor.clock = Box::new(FakeClock(actor.clock.now() + Duration::from_secs(3601)));
        assert!(call(&mut actor, &claude, set(60)).error.is_none());
    }

    /// Timers type into a real PTY and press Return separately; refuse what
    /// would misbehave; agents only ever reach their own timers.
    #[test]
    fn timers_type_into_sessions_and_agents_only_touch_their_own() {
        let folder = std::env::temp_dir().join(format!("tervy-timers-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let (sender, messages) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(folder.join("config.toml"), None, sender, events);
        actor.store = Some(Store::open(&folder.join("state.db")).unwrap());
        actor.config = config::parse(
            &format!(
                "[[projects]]\nid='p'\nname='Shop'\npath={:?}\n[[projects.processes]]\nid='echo'\nname='Echo'\ncommand='cat'\nstop_timeout_secs=1\n",
                folder.to_string_lossy()
            ),
            &folder,
        )
        .unwrap();
        actor.sync_processes();
        let echo = actor
            .entries
            .iter()
            .find(|(_, entry)| entry.info.process.as_deref() == Some("echo"))
            .map(|(id, _)| *id)
            .unwrap();
        actor.command(Command::Start(echo));
        let pump = |actor: &mut Actor, done: &dyn Fn(&mut Actor) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !done(actor) {
                if std::time::Instant::now() >= deadline {
                    let handle = actor
                        .entries
                        .values()
                        .find_map(|e| e.session.as_ref().map(|s| s.handle.clone()));
                    let text = handle.map(|h| {
                        tervy_term::text::tail(&h.term.lock(), 50, 1 << 16, None)
                            .lines
                            .join("|")
                    });
                    panic!(
                        "timed out; timers={:?} output={text:?} status={:?}",
                        actor.scheduled.all().len(),
                        actor
                            .entries
                            .values()
                            .map(|e| e.info.status.clone())
                            .collect::<Vec<_>>()
                    );
                }
                if let Ok(message) = messages.recv_timeout(Duration::from_millis(20)) {
                    actor.message(message);
                }
                actor.timers();
            }
        };
        let output = |actor: &mut Actor| {
            let handle = actor.entries[&echo]
                .session
                .as_ref()
                .map(|s| s.handle.clone());
            handle.map_or_else(String::new, |handle| {
                tervy_term::text::tail(&handle.term.lock(), 50, 1 << 16, None)
                    .lines
                    .join("\n")
            })
        };
        pump(&mut actor, &|actor| actor.entries[&echo].session.is_some());
        let set = |actor: &mut Actor, message: &str, when_idle| {
            actor.command(Command::SetTimer {
                session: echo,
                request: timers::Request {
                    message: message.into(),
                    delay_minutes: 0,
                    when_idle,
                    every_minutes: None,
                },
            });
        };
        set(&mut actor, "hello timer", false);
        // cat echoes the line back only once Return arrives.
        pump(&mut actor, &|actor| {
            output(actor)
                .lines()
                .filter(|line| line.trim() == "hello timer")
                .count()
                == 2
        });
        set(&mut actor, "line one\nline two", false);
        set(&mut actor, "idle please", true);
        pump(&mut actor, &|actor| actor.scheduled.all().is_empty());
        let notices: Vec<String> = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter_map(|event| match event {
                CoreEvent::Notice(text) => Some(text),
                _ => None,
            })
            .collect();
        assert!(
            notices
                .iter()
                .any(|n| n == "Timer sent to Echo: “hello timer”"),
            "{notices:?}"
        );
        assert!(
            notices.iter().any(|n| n.contains("would run each line")),
            "{notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|n| n.contains("needs a Claude or Codex agent")),
            "{notices:?}"
        );
        assert!(
            !output(&mut actor).contains("line one"),
            "multi-line never typed"
        );
        // Stop cat while the real clock still drives its stop deadlines.
        actor.command(Command::Stop(echo));
        pump(&mut actor, &|actor| actor.entries[&echo].session.is_none());
        // Agents: their own session only, and the user hears about it.
        let agent = |actor: &mut Actor, name: &str| {
            let record = agent::Record {
                id: uuid::Uuid::new_v4().to_string(),
                project: "p".into(),
                name: name.into(),
                cwd: folder.clone(),
                role: agent::Role::Primary,
                launch_args: vec![],
                provider: agent::Provider::Claude,
                session_id: None,
                parent: None,
                snapshot_at: None,
            };
            let id = actor.agent_entry(record.clone(), agent::Request::New);
            let entry = actor.entries.get_mut(&id).unwrap();
            entry.info.launch = LaunchId(9);
            entry.info.status = SessionStatus::Running;
            entry.exited = false;
            (record.id, entry.agent.as_ref().unwrap().token.clone(), id)
        };
        let alice = agent(&mut actor, "Alice");
        let bob = agent(&mut actor, "Bob");
        let call = |actor: &mut Actor, who: &(String, String, SessionId), operation| {
            let (reply, receive) = mpsc::sync_channel(1);
            actor.mcp_request(mcp::Request {
                envelope: mcp::Envelope {
                    agent_id: who.0.clone(),
                    launch: 9,
                    token: who.1.clone(),
                    operation,
                },
                reply,
            });
            receive.try_recv().unwrap()
        };
        let set_by_agent = mcp::Operation::SetTimer {
            request: timers::Request {
                message: "check the build".into(),
                delay_minutes: 30,
                when_idle: true,
                every_minutes: None,
            },
        };
        let timer = call(&mut actor, &alice, set_by_agent).result.unwrap();
        assert_eq!(timer["when"], "in 30 min, when idle");
        assert_eq!(timer["set_by"], "Alice");
        assert!(
            std::iter::from_fn(|| receiver.try_recv().ok()).any(|event| matches!(
                event,
                CoreEvent::Notice(text) if text.starts_with("Alice set a timer on itself")
            ))
        );
        let id = timer["id"].as_u64().unwrap();
        assert_eq!(
            call(&mut actor, &bob, mcp::Operation::ListTimers)
                .result
                .unwrap(),
            serde_json::json!([])
        );
        assert!(
            call(&mut actor, &bob, mcp::Operation::CancelTimer { id })
                .error
                .unwrap()
                .contains("No timer")
        );
        assert_eq!(actor.scheduled.all().len(), 1);
        assert_eq!(actor.scheduled.all()[0].session, alice.2);
        // Due, idle, but the agent has no running PTY here: dropped with a notice.
        actor
            .entries
            .get_mut(&alice.2)
            .unwrap()
            .agent
            .as_mut()
            .unwrap()
            .info
            .status = agent::Status::Idle;
        actor.clock = Box::new(FakeClock(actor.clock.now() + Duration::from_secs(31 * 60)));
        actor.timers();
        assert!(actor.scheduled.all().is_empty());
        assert!(
            std::iter::from_fn(|| receiver.try_recv().ok()).any(|event| matches!(
                event,
                CoreEvent::Notice(text) if text.contains("not running")
            ))
        );
        assert!(
            call(&mut actor, &alice, mcp::Operation::CancelTimer { id })
                .error
                .is_some()
        );
        drop(actor);
        let _ = std::fs::remove_dir_all(folder);
    }
    /// A crashed process waiting on its retry has no session; stop must
    /// still cancel the retry, and start must not double-start it.
    #[test]
    fn mcp_stop_cancels_a_scheduled_retry() {
        let folder = std::env::temp_dir().join(format!("tervy-mcp-retry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let (sender, messages) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(folder.join("config.toml"), None, sender, events);
        actor.store = Some(Store::open(&folder.join("state.db")).unwrap());
        actor.config = config::parse(
            &format!(
                "[[projects]]\nid='p'\nname='Shop'\npath={:?}\n[[projects.processes]]\nid='worker'\nname='Worker'\ncommand='exit 2'\nrestart={{policy='on-failure',max_retries=5}}\n",
                folder.to_string_lossy()
            ),
            &folder,
        )
        .unwrap();
        actor.sync_processes();
        let record = agent::Record {
            id: uuid::Uuid::new_v4().to_string(),
            project: "p".into(),
            name: "Codex".into(),
            cwd: folder.clone(),
            role: agent::Role::Primary,
            launch_args: vec![],
            provider: agent::Provider::Codex,
            session_id: None,
            parent: None,
            snapshot_at: None,
        };
        let id = actor.agent_entry(record.clone(), agent::Request::New);
        let entry = actor.entries.get_mut(&id).unwrap();
        entry.info.launch = LaunchId(3);
        entry.info.status = SessionStatus::Running;
        entry.exited = false;
        let token = entry.agent.as_ref().unwrap().token.clone();
        let call = |actor: &mut Actor, operation| {
            let (reply, receive) = mpsc::sync_channel(1);
            actor.mcp_request(mcp::Request {
                envelope: mcp::Envelope {
                    agent_id: record.id.clone(),
                    launch: 3,
                    token: token.clone(),
                    operation,
                },
                reply,
            });
            let reply = receive.try_recv().unwrap();
            assert!(reply.error.is_none(), "{:?}", reply.error);
            reply.result.unwrap()
        };
        let worker = || mcp::Operation::StartProcess {
            process: "worker".into(),
        };
        let pump_until = |actor: &mut Actor, done: &dyn Fn(&mut Actor) -> bool, secs| {
            let deadline = std::time::Instant::now() + Duration::from_secs(secs);
            while !done(actor) && std::time::Instant::now() < deadline {
                if let Ok(message) = messages.recv_timeout(Duration::from_millis(20)) {
                    actor.message(message);
                }
                actor.timers();
            }
            done(actor)
        };
        call(&mut actor, worker());
        let listed =
            |actor: &mut Actor| call(actor, mcp::Operation::ListProcesses)["processes"][0].clone();
        assert!(pump_until(
            &mut actor,
            &|actor| listed(actor)["restart_scheduled"] == true,
            20
        ));
        assert_eq!(listed(&mut actor)["status"], "failed");
        let again = call(&mut actor, worker());
        assert_eq!(
            again["note"],
            "Already running or starting; nothing changed"
        );
        let stopped = call(
            &mut actor,
            mcp::Operation::StopProcess {
                process: "worker".into(),
            },
        );
        assert_eq!(stopped["requested"], "stopped");
        assert!(pump_until(
            &mut actor,
            &|actor| listed(actor)["status"] == "stopped",
            20
        ));
        assert_eq!(listed(&mut actor)["restart_scheduled"], false);
        // The canceled retry (1s backoff) must not fire.
        assert!(!pump_until(
            &mut actor,
            &|actor| listed(actor)["status"] != "stopped",
            3
        ));
        let actions: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter_map(|event| match event {
                CoreEvent::AgentProcessAction { action, .. } => Some(action),
                _ => None,
            })
            .collect();
        assert_eq!(actions, ["started", "stopped"]);
        drop(actor);
        let _ = std::fs::remove_dir_all(folder);
    }
    #[test]
    fn mcp_todos_are_project_scoped_signed_and_read_only_for_sides() {
        let (sender, _) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(PathBuf::new(), None, sender, events);
        actor.store = Some(Store::open(std::path::Path::new(":memory:")).unwrap());
        let agent = |actor: &mut Actor, project: &str, name: &str, role| {
            let record = agent::Record {
                id: uuid::Uuid::new_v4().to_string(),
                project: project.into(),
                name: name.into(),
                cwd: PathBuf::from("/tmp"),
                role,
                launch_args: vec![],
                provider: agent::Provider::Claude,
                session_id: None,
                parent: None,
                snapshot_at: None,
            };
            let id = actor.agent_entry(record.clone(), agent::Request::New);
            let entry = actor.entries.get_mut(&id).unwrap();
            entry.info.launch = LaunchId(5);
            entry.info.status = SessionStatus::Running;
            entry.exited = false;
            (record.id, entry.agent.as_ref().unwrap().token.clone())
        };
        let builder = agent(&mut actor, "p", "Builder", agent::Role::Primary);
        let side = agent(&mut actor, "p", "Question", agent::Role::Side);
        let stranger = agent(&mut actor, "q", "Stranger", agent::Role::Primary);
        let call = |actor: &mut Actor, who: &(String, String), operation| {
            let (reply, receive) = mpsc::sync_channel(1);
            actor.mcp_request(mcp::Request {
                envelope: mcp::Envelope {
                    agent_id: who.0.clone(),
                    launch: 5,
                    token: who.1.clone(),
                    operation,
                },
                reply,
            });
            receive.try_recv().unwrap()
        };
        while receiver.try_recv().is_ok() {}
        let created = call(
            &mut actor,
            &builder,
            mcp::Operation::WriteTodo {
                write: todos::Write {
                    title: Some("Add billing page".into()),
                    ..Default::default()
                },
            },
        )
        .result
        .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["status"], "todo");
        // The UI hears about agent changes, with a refreshed list.
        let mut saw_saved = false;
        let mut saw_list = false;
        while let Ok(event) = receiver.try_recv() {
            match event {
                CoreEvent::TodoSaved { from_ui, .. } => saw_saved = !from_ui,
                CoreEvent::TodosListed { project, items } => {
                    saw_list = project == "p" && items.len() == 1
                }
                _ => {}
            }
        }
        assert!(saw_saved && saw_list);
        let commented = call(
            &mut actor,
            &builder,
            mcp::Operation::CommentTodo {
                id: id.clone(),
                body: "Routes done".into(),
            },
        )
        .result
        .unwrap();
        assert_eq!(commented["comment_count"], 1, "writes return a short ack");
        assert!(commented.get("comments").is_none());
        let read = call(
            &mut actor,
            &builder,
            mcp::Operation::ReadTodo { id: id.clone() },
        )
        .result
        .unwrap();
        assert_eq!(read["comments"][0]["author"], "Builder");
        assert_eq!(read["comments_omitted"], 0);
        // Side conversations read but cannot write or comment.
        let listed = call(
            &mut actor,
            &side,
            mcp::Operation::ListTodos {
                status: None,
                query: String::new(),
                limit: 50,
                offset: 0,
            },
        )
        .result
        .unwrap();
        assert_eq!(listed["todos"][0]["id"], id);
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["next_offset"], serde_json::Value::Null);
        for operation in [
            mcp::Operation::CommentTodo {
                id: id.clone(),
                body: "x".into(),
            },
            mcp::Operation::WriteTodo {
                write: todos::Write {
                    title: Some("Sneaky".into()),
                    ..Default::default()
                },
            },
        ] {
            assert!(
                call(&mut actor, &side, operation)
                    .error
                    .unwrap()
                    .contains("Read-only")
            );
        }
        // Another project's agent sees nothing.
        assert!(
            call(
                &mut actor,
                &stranger,
                mcp::Operation::ReadTodo { id: id.clone() }
            )
            .error
            .unwrap()
            .contains("No todo")
        );
        let empty = call(
            &mut actor,
            &stranger,
            mcp::Operation::ListTodos {
                status: None,
                query: String::new(),
                limit: 50,
                offset: 0,
            },
        )
        .result
        .unwrap();
        assert_eq!(empty["todos"], serde_json::json!([]));
        assert_eq!(empty["total"], 0);
        // Paging, and read_todo keeps the newest comments within its budget.
        for n in 0..5 {
            call(
                &mut actor,
                &builder,
                mcp::Operation::WriteTodo {
                    write: todos::Write {
                        title: Some(format!("Step {n}")),
                        ..Default::default()
                    },
                },
            );
        }
        let page = call(
            &mut actor,
            &builder,
            mcp::Operation::ListTodos {
                status: None,
                query: String::new(),
                limit: 2,
                offset: 2,
            },
        )
        .result
        .unwrap();
        assert_eq!(
            (
                page["total"].as_u64(),
                page["todos"].as_array().unwrap().len()
            ),
            (Some(6), 2)
        );
        assert_eq!(page["next_offset"], 4);
        let long = "x".repeat(todos::MAX_COMMENT);
        for _ in 0..10 {
            call(
                &mut actor,
                &builder,
                mcp::Operation::CommentTodo {
                    id: id.clone(),
                    body: long.clone(),
                },
            );
        }
        let read = call(
            &mut actor,
            &builder,
            mcp::Operation::ReadTodo { id: id.clone() },
        )
        .result
        .unwrap();
        let kept = read["comments"].as_array().unwrap();
        assert!(kept.len() < 11 && kept.len() >= 4, "{}", kept.len());
        assert_eq!(
            read["comments_omitted"].as_u64().unwrap() as usize + kept.len(),
            11
        );
        assert!(serde_json::to_string(&read).unwrap().len() < mcp::MAX_OUTPUT_BYTES + 1024);
        // Templates: global ones everywhere, project ones only at home.
        let store = actor.store.as_ref().unwrap();
        let global = store
            .write_template(&templates::Write {
                name: "Review".into(),
                body: "Review {{file}} for {{risk}}".into(),
                ..Default::default()
            })
            .unwrap();
        let local = store
            .write_template(&templates::Write {
                project: Some("p".into()),
                name: "Deploy".into(),
                body: "Deploy to {{env}}".into(),
                ..Default::default()
            })
            .unwrap();
        let mine = call(
            &mut actor,
            &side,
            mcp::Operation::ListTemplates {
                query: String::new(),
            },
        )
        .result
        .unwrap();
        assert_eq!(mine.as_array().unwrap().len(), 2);
        assert_eq!(mine[0]["placeholders"], serde_json::json!(["file", "risk"]));
        assert!(mine[0].get("body").is_none());
        let theirs = call(
            &mut actor,
            &stranger,
            mcp::Operation::ListTemplates {
                query: String::new(),
            },
        )
        .result
        .unwrap();
        assert_eq!(theirs.as_array().unwrap().len(), 1);
        assert_eq!(theirs[0]["id"], global.id);
        assert!(
            call(
                &mut actor,
                &stranger,
                mcp::Operation::ReadTemplate {
                    id: local.id.clone()
                }
            )
            .error
            .unwrap()
            .contains("No template")
        );
        let read = call(
            &mut actor,
            &builder,
            mcp::Operation::ReadTemplate { id: local.id },
        )
        .result
        .unwrap();
        assert_eq!(read["body"], "Deploy to {{env}}");
    }
    #[test]
    fn mcp_library_calls_require_live_launch_and_primary_role_for_writes() {
        let (sender, _) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(PathBuf::new(), None, sender, events);
        actor.store = Some(Store::open(std::path::Path::new(":memory:")).unwrap());
        let record = agent::Record {
            id: uuid::Uuid::new_v4().to_string(),
            project: "p".into(),
            name: "Agent".into(),
            cwd: PathBuf::from("/tmp"),
            role: agent::Role::Primary,
            launch_args: vec![],
            provider: agent::Provider::Claude,
            session_id: None,
            parent: None,
            snapshot_at: None,
        };
        let id = actor.agent_entry(record.clone(), agent::Request::New);
        let entry = actor.entries.get_mut(&id).unwrap();
        entry.info.launch = LaunchId(7);
        entry.info.status = SessionStatus::Running;
        entry.exited = false;
        let token = entry.agent.as_ref().unwrap().token.clone();
        let operation = mcp::Operation::ListSkills {
            query: "none".into(),
            limit: 10,
            offset: 0,
        };
        let call = |actor: &mut Actor, launch, operation| {
            let (reply, receive) = mpsc::sync_channel(1);
            actor.mcp_request(mcp::Request {
                envelope: mcp::Envelope {
                    agent_id: record.id.clone(),
                    launch,
                    token: token.clone(),
                    operation,
                },
                reply,
            });
            receive.try_recv().unwrap()
        };
        assert!(call(&mut actor, 6, operation.clone()).error.is_some());
        assert!(call(&mut actor, 7, operation.clone()).error.is_none());
        let created = call(
            &mut actor,
            7,
            mcp::Operation::WriteNote {
                write: notes::Write {
                    id: None,
                    title: "Ideas".into(),
                    body: "First idea".into(),
                    expected_revision: None,
                },
            },
        )
        .result
        .unwrap();
        let note_id = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["revision"], 1);
        let listed_notes = call(
            &mut actor,
            7,
            mcp::Operation::ListNotes {
                query: "first".into(),
                limit: 10,
                offset: 0,
            },
        )
        .result
        .unwrap();
        assert_eq!(listed_notes[0]["id"], note_id);
        assert!(listed_notes[0].get("body").is_none());
        let read_note = call(
            &mut actor,
            7,
            mcp::Operation::ReadNote {
                id: note_id.clone(),
            },
        )
        .result
        .unwrap();
        assert_eq!(read_note["body"], "First idea");
        let edit_note = mcp::Operation::WriteNote {
            write: notes::Write {
                id: Some(note_id.clone()),
                title: "Ideas".into(),
                body: "Updated idea".into(),
                expected_revision: Some(1),
            },
        };
        assert_eq!(
            call(&mut actor, 7, edit_note.clone()).result.unwrap()["revision"],
            2
        );
        assert!(
            call(&mut actor, 7, edit_note)
                .error
                .unwrap()
                .contains("changed")
        );
        let mut meeting = meetings::Meeting::new(PathBuf::from("/tmp/tervy-mcp-meeting"));
        meeting.status = meetings::Status::Ready;
        meeting.title = "Planning".into();
        meeting.notes = "## Summary\n\nOriginal notes.".into();
        meeting.transcript = "Private transcript".into();
        actor
            .store
            .as_ref()
            .unwrap()
            .save_meeting(&mut meeting)
            .unwrap();
        let listed = call(
            &mut actor,
            7,
            mcp::Operation::ListMeetings {
                query: "original".into(),
                limit: 10,
                offset: 0,
            },
        );
        let listed = listed.result.unwrap();
        assert_eq!(listed[0]["id"], meeting.id);
        assert!(listed[0].get("notes").is_none());
        let read = call(
            &mut actor,
            7,
            mcp::Operation::ReadMeeting {
                id: meeting.id.clone(),
            },
        )
        .result
        .unwrap();
        assert_eq!(read["notes"], meeting.notes);
        assert!(read.get("transcript").is_none());
        assert!(read.get("audio_path").is_none());
        let edit = mcp::Operation::EditMeeting {
            edit: mcp::MeetingEdit {
                id: meeting.id.clone(),
                expected_revision: meeting.revision,
                title: Some("Planning review".into()),
                notes: Some("## Decisions\n\nApproved.".into()),
            },
        };
        assert!(call(&mut actor, 6, edit.clone()).error.is_some());
        let edited = call(&mut actor, 7, edit.clone());
        assert!(edited.error.is_none());
        assert_eq!(edited.result.unwrap()["revision"], 2);
        let saved_meeting = actor
            .store
            .as_ref()
            .unwrap()
            .meeting(&meeting.id)
            .unwrap()
            .unwrap();
        assert_eq!(saved_meeting.title, "Planning review");
        assert_eq!(saved_meeting.notes, "## Decisions\n\nApproved.");
        assert!(call(&mut actor, 7, edit).error.unwrap().contains("changed"));
        actor
            .entries
            .get_mut(&id)
            .unwrap()
            .agent
            .as_mut()
            .unwrap()
            .info
            .record
            .role = agent::Role::Side;
        assert!(
            call(
                &mut actor,
                7,
                mcp::Operation::WriteSkill {
                    write: skills::Write {
                        id: None,
                        source: "claude".into(),
                        name: "test-skill".into(),
                        content: "---\nname: test-skill\ndescription: Test\n---\n".into(),
                        expected_revision: None,
                    }
                }
            )
            .error
            .unwrap()
            .contains("Read-only")
        );
        assert!(call(&mut actor, 7, operation).error.is_none());
        assert_eq!(
            call(&mut actor, 7, mcp::Operation::ReadNote { id: note_id })
                .result
                .unwrap()["body"],
            "Updated idea"
        );
        assert!(
            call(
                &mut actor,
                7,
                mcp::Operation::WriteNote {
                    write: notes::Write {
                        id: None,
                        title: "Blocked".into(),
                        body: String::new(),
                        expected_revision: None,
                    }
                }
            )
            .error
            .unwrap()
            .contains("Read-only")
        );
        assert!(
            call(
                &mut actor,
                7,
                mcp::Operation::EditMeeting {
                    edit: mcp::MeetingEdit {
                        id: meeting.id.clone(),
                        expected_revision: saved_meeting.revision,
                        title: None,
                        notes: Some("Should fail".into()),
                    }
                }
            )
            .error
            .unwrap()
            .contains("Read-only")
        );
        assert!(
            call(
                &mut actor,
                7,
                mcp::Operation::ReadMeeting { id: meeting.id }
            )
            .error
            .is_none()
        );
        let mut saw_meeting = false;
        while let Ok(event) = receiver.try_recv() {
            saw_meeting |= matches!(&event, CoreEvent::MeetingUpdated(_));
        }
        assert!(saw_meeting);
    }
    #[test]
    fn a_side_cannot_adopt_its_parent_id_or_a_nonfork_session_start() {
        let parent = uuid::Uuid::new_v4().to_string();
        for (source, session_id) in [
            ("fork", Some(parent.clone())),
            ("resume", Some(uuid::Uuid::new_v4().to_string())),
            ("fork", None),
        ] {
            let (sender, _) = mpsc::channel();
            let (events, receiver) = async_channel::unbounded();
            let mut actor = Actor::new(PathBuf::new(), None, sender, events);
            let record = agent::Record {
                id: uuid::Uuid::new_v4().to_string(),
                project: "p".into(),
                name: "Side".into(),
                cwd: PathBuf::from("/tmp"),
                role: agent::Role::Side,
                launch_args: vec![],
                provider: crate::agent::Provider::Claude,
                session_id: None,
                parent: Some(uuid::Uuid::new_v4().to_string()),
                snapshot_at: Some(1),
            };
            let id = actor.agent_entry(
                record.clone(),
                agent::Request::Fork {
                    parent_session_id: parent.clone(),
                    question: "Why?".into(),
                },
            );
            let entry = actor.entries.get_mut(&id).unwrap();
            entry.info.launch = LaunchId(9);
            entry.info.status = SessionStatus::Starting;
            entry.exited = false;
            let token = entry.agent.as_ref().unwrap().token.clone();
            actor.hook(ipc::HookEvent {
                agent_id: record.id,
                launch: 9,
                token,
                event: "SessionStart".into(),
                session_id,
                source: Some(source.into()),
                ..Default::default()
            });
            assert!(
                actor.entries[&id]
                    .agent
                    .as_ref()
                    .unwrap()
                    .info
                    .record
                    .session_id
                    .is_none()
            );
            assert!(
                std::iter::from_fn(|| receiver.try_recv().ok())
                    .any(|event| matches!(event, CoreEvent::ConfigError(_)))
            );
        }
    }
    #[test]
    fn stale_or_unauthenticated_hooks_cannot_update_agent_and_rate_is_bounded() {
        let (sender, _) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(PathBuf::new(), None, sender, events);
        let record = agent::Record {
            id: uuid::Uuid::new_v4().to_string(),
            project: "p".into(),
            name: "Claude".into(),
            cwd: PathBuf::from("/tmp"),
            role: agent::Role::Primary,
            launch_args: vec![],
            provider: crate::agent::Provider::Claude,
            parent: None,
            snapshot_at: None,
            session_id: Some(uuid::Uuid::new_v4().to_string()),
        };
        let id = actor.agent_entry(record.clone(), agent::Request::New);
        let entry = actor.entries.get_mut(&id).unwrap();
        entry.info.launch = LaunchId(9);
        entry.exited = false;
        let token = entry.agent.as_ref().unwrap().token.clone();
        let event = ipc::HookEvent {
            agent_id: record.id,
            launch: 9,
            token,
            event: "UserPromptSubmit".into(),
            ..Default::default()
        };
        actor.hook(ipc::HookEvent {
            launch: 8,
            ..event.clone()
        });
        actor.hook(ipc::HookEvent {
            token: "wrong".into(),
            ..event.clone()
        });
        assert!(receiver.is_empty());
        actor.hook(event.clone());
        assert_eq!(
            actor.entries[&id].agent.as_ref().unwrap().info.status,
            agent::Status::Working
        );
        while receiver.try_recv().is_ok() {}
        for _ in 0..150 {
            actor.hook(event.clone());
        }
        let mut count = 0;
        while receiver.try_recv().is_ok() {
            count += 1;
        }
        assert!(count <= 99);
        // A late SessionStart must not recreate an agent deleted while stopping.
        let folder =
            std::env::temp_dir().join(format!("tervy-removed-hook-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        let store = Store::open(&folder.join("state.db")).unwrap();
        store
            .save_agent(&actor.entries[&id].agent.as_ref().unwrap().info.record)
            .unwrap();
        actor.store = Some(store);
        actor.clock = Box::new(FakeClock(Duration::from_secs(2)));
        actor.remove_session(id);
        actor.hook(ipc::HookEvent {
            event: "SessionStart".into(),
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            ..event.clone()
        });
        assert!(actor.store.as_ref().unwrap().agents().unwrap().is_empty());
        actor
            .entries
            .get_mut(&id)
            .unwrap()
            .agent
            .as_mut()
            .unwrap()
            .exited();
        actor.entries.get_mut(&id).unwrap().exited = true;
        actor.hook(ipc::HookEvent {
            event: "PermissionRequest".into(),
            ..event
        });
        assert_eq!(
            actor.entries[&id].agent.as_ref().unwrap().info.status,
            agent::Status::Exited
        );
        drop(actor);
        std::fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn recovery_pauses_due_retries_without_dropping_them() {
        let (sender, _) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(PathBuf::new(), None, sender, events);
        actor.config = config::parse(
            "[[projects]]\nid='p'\nname='P'\npath='/tmp'\n[[projects.processes]]\nid='worker'\nname='Worker'\ncommand='exit 1'\nrestart={policy='on-failure',max_retries=5}",
            &PathBuf::from("/tmp"),
        ).unwrap();
        actor.sync_processes();
        while receiver.try_recv().is_ok() {}
        let process = actor
            .entries
            .get_mut(&SessionId(1))
            .unwrap()
            .process
            .as_mut()
            .unwrap();
        process.start(true);
        process.spawn_failed("failed".into(), Duration::ZERO);
        actor.clock = Box::new(FakeClock(Duration::from_secs(2)));
        actor.recovery_pending = true;
        actor.timers();
        assert!(receiver.is_empty());
        assert_eq!(
            actor.entries[&SessionId(1)]
                .process
                .as_ref()
                .unwrap()
                .retry_at,
            Some(Duration::from_secs(1))
        );
    }
    #[test]
    fn configured_stop_respects_grace_and_three_second_escalation() {
        let config = config::parse(
            "[[projects]]\nid='p'\nname='P'\npath='/tmp'\n[[projects.processes]]\nid='p'\nname='P'\ncommand='sleep 10'\nstop_timeout_secs=1",
            &PathBuf::from("/tmp"),
        ).unwrap();
        let mut clock = FakeClock(Duration::from_secs(10));
        let mut stop = StopPlan::for_process(clock.now(), &config.projects[0].processes[0]);
        assert_eq!(stop.due_signal(clock.now()), Some(libc::SIGINT));
        clock.0 += Duration::from_millis(999);
        assert_eq!(stop.due_signal(clock.now()), None);
        clock.0 += Duration::from_millis(1);
        assert_eq!(stop.due_signal(clock.now()), Some(libc::SIGTERM));
        clock.0 += Duration::from_millis(2999);
        assert_eq!(stop.due_signal(clock.now()), None);
        clock.0 += Duration::from_millis(1);
        assert_eq!(stop.due_signal(clock.now()), Some(libc::SIGKILL));
    }
    #[test]
    fn escalation_uses_deadlines_and_stale_lifecycle_is_ignored() {
        let mut clock = FakeClock(Duration::ZERO);
        let mut stop = StopPlan::new(clock.now());
        assert_eq!(stop.due_signal(clock.now()), Some(libc::SIGHUP));
        clock.0 = Duration::from_secs(1);
        assert_eq!(stop.due_signal(clock.now()), None);
        clock.0 = Duration::from_secs(2);
        assert_eq!(stop.due_signal(clock.now()), Some(libc::SIGTERM));
        clock.0 = Duration::from_secs(5);
        assert_eq!(stop.due_signal(clock.now()), Some(libc::SIGKILL));
        let (sender, _) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(PathBuf::new(), None, sender, events);
        actor.entries.insert(
            SessionId(1),
            Entry {
                agent: None,
                cwd: None,
                process: None,
                desired: None,
                history: None,
                joining: false,
                info: SessionInfo {
                    agent: None,
                    process: None,
                    config_changed: false,
                    pid: None,
                    id: SessionId(1),
                    launch: LaunchId(2),
                    project: "a".into(),
                    name: "Shell".into(),
                    status: SessionStatus::Running,
                },
                session: None,
                size: Dimensions::default(),
                stopping: None,
                close: false,
                restart: false,
                drained: false,
                exited: false,
            },
        );
        actor.message(Message::Lifecycle {
            id: SessionId(1),
            launch: LaunchId(1),
            signal: TerminalSignal::Exit,
        });
        assert!(!actor.entries[&SessionId(1)].drained);
        assert!(receiver.is_empty());
        actor.stop(SessionId(1), true, false);
        assert!(matches!(
            actor.entries[&SessionId(1)].info.status,
            SessionStatus::Stopping
        ));
        assert!(actor.entries[&SessionId(1)].close);
    }
    #[test]
    fn codex_title_after_notify_persists_identity_and_updates_the_ui() {
        let (sender, _) = mpsc::channel();
        let (events, receiver) = async_channel::unbounded();
        let mut actor = Actor::new(PathBuf::new(), None, sender, events);
        actor.store = Some(Store::open(std::path::Path::new(":memory:")).unwrap());
        let record = agent::Record {
            id: uuid::Uuid::new_v4().to_string(),
            project: "p".into(),
            name: "Codex".into(),
            cwd: PathBuf::from("/tmp"),
            role: agent::Role::Primary,
            launch_args: vec![],
            provider: agent::Provider::Codex,
            parent: None,
            snapshot_at: None,
            session_id: None,
        };
        let id = actor.agent_entry(record.clone(), agent::Request::New);
        let entry = actor.entries.get_mut(&id).unwrap();
        entry.info.launch = LaunchId(9);
        entry.info.status = SessionStatus::Running;
        entry.exited = false;
        let token = entry.agent.as_ref().unwrap().token.clone();
        let thread = "20000000-0000-4000-8000-000000000002";
        actor.hook(ipc::HookEvent {
            agent_id: record.id,
            launch: 9,
            token,
            event: "agent-turn-complete".into(),
            session_id: Some(thread.into()),
            ..Default::default()
        });
        while receiver.try_recv().is_ok() {}
        let title = "20000000-0000-4000-8000-0000000...";
        actor.command(Command::AgentTitle {
            id,
            launch: LaunchId(8),
            title: title.into(),
        });
        assert!(receiver.is_empty());
        assert!(actor.store.as_ref().unwrap().agents().unwrap().is_empty());
        actor.command(Command::AgentTitle {
            id,
            launch: LaunchId(9),
            title: title.into(),
        });
        let saved = actor.store.as_ref().unwrap().agents().unwrap();
        assert_eq!(saved[0].session_id.as_deref(), Some(thread));
        let CoreEvent::SessionChanged(info) = receiver.try_recv().unwrap() else {
            panic!("missing UI update")
        };
        assert_eq!(info.status, SessionStatus::Running);
        let agent = info.agent.unwrap();
        assert_eq!(agent.status, agent::Status::Idle);
        assert_eq!(agent.record.session_id.as_deref(), Some(thread));
    }
}
