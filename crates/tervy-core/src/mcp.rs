//! Local MCP stdio endpoint and bounded request/reply bridge to the supervisor.
//! The bridge never opens state.db; the supervisor checks every operation.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

const MAX_MESSAGE: u64 = 524_288;
pub const MAX_MCP_NOTES: usize = 128 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeetingEdit {
    pub id: String,
    pub expected_revision: u64,
    pub title: Option<String>,
    pub notes: Option<String>,
}

impl MeetingEdit {
    pub fn validate(&self) -> Result<(), String> {
        if uuid::Uuid::parse_str(&self.id).is_err() || self.expected_revision == 0 {
            return Err("Edit requires a meeting ID and current revision".into());
        }
        if self.title.is_none() && self.notes.is_none() {
            return Err("Provide a title or notes to edit".into());
        }
        if self.title.as_ref().is_some_and(|title| {
            let title = title.trim();
            title.is_empty() || title.len() > 160 || title.contains(['\n', '\r', '\0'])
        }) {
            return Err("Meeting title must be one line, 1–160 bytes".into());
        }
        if self
            .notes
            .as_ref()
            .is_some_and(|notes| notes.len() > MAX_MCP_NOTES || notes.contains('\0'))
        {
            return Err("MCP meeting notes must be at most 128 KiB and contain no NUL".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    ListSkills {
        query: String,
        limit: usize,
        offset: usize,
    },
    ReadSkill {
        id: String,
    },
    WriteSkill {
        write: crate::skills::Write,
    },
    DeleteSkill {
        id: String,
        revision: String,
    },
    ReadSkillFile {
        id: String,
        path: String,
    },
    WriteSkillFile {
        write: crate::skills::FileWrite,
    },
    ListNotes {
        query: String,
        limit: usize,
        offset: usize,
    },
    ReadNote {
        id: String,
    },
    WriteNote {
        write: crate::notes::Write,
    },
    DeleteNote {
        id: String,
        revision: i64,
    },
    ListMeetings {
        query: String,
        limit: usize,
        offset: usize,
    },
    ReadMeeting {
        id: String,
    },
    EditMeeting {
        edit: MeetingEdit,
    },
    /// Timers on the calling agent's own session.
    SetTimer {
        request: crate::timers::Request,
    },
    ListTimers,
    CancelTimer {
        id: u64,
    },
    /// Prompt templates visible in the calling agent's project.
    ListTemplates {
        query: String,
    },
    ReadTemplate {
        id: String,
    },
    /// Todos of the calling agent's project.
    ListTodos {
        status: Option<crate::todos::Status>,
        query: String,
        limit: usize,
        offset: usize,
    },
    ReadTodo {
        id: String,
    },
    WriteTodo {
        write: crate::todos::Write,
    },
    CommentTodo {
        id: String,
        body: String,
    },
    /// Processes of the calling agent's project.
    ListProcesses,
    ReadProcessOutput {
        process: String,
        lines: usize,
        filter: Option<String>,
    },
    StartProcess {
        process: String,
    },
    RestartProcess {
        process: String,
    },
    StopProcess {
        process: String,
    },
}

/// Lines and text returned by one read_process_output call.
pub const MAX_OUTPUT_LINES: usize = 2000;
/// About 12k tokens: stays under agent CLIs' MCP output limits (Claude Code
/// defaults to 25k tokens) even though replies carry text and structured
/// copies.
pub const MAX_OUTPUT_BYTES: usize = 48 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub agent_id: String,
    pub launch: u64,
    pub token: String,
    pub operation: Operation,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Reply {
    pub result: Option<Value>,
    pub error: Option<String>,
}

pub struct Request {
    pub envelope: Envelope,
    pub reply: mpsc::SyncSender<Reply>,
}

pub struct Server {
    pub path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    pub fn bind(path: PathBuf, send: impl Fn(Request) + Send + Sync + 'static) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("Missing MCP socket directory"))?;
        let meta = std::fs::symlink_metadata(parent)?;
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::other(
                "MCP socket directory is not owned by this user",
            ));
        }
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
                return Err(io::Error::other(
                    "Refusing to replace a non-owned MCP socket",
                ));
            }
            std::fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let send = Arc::new(send);
        let active = Arc::new(AtomicUsize::new(0));
        let thread = std::thread::Builder::new()
            .name("tervy-mcp-ipc".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut stream) = incoming else { continue };
                    if active.load(Ordering::Acquire) >= 16 {
                        continue;
                    }
                    active.fetch_add(1, Ordering::AcqRel);
                    let active_worker = active.clone();
                    let send = send.clone();
                    if std::thread::Builder::new()
                        .name("tervy-mcp-call".into())
                        .spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                            let response = (|| -> Result<Reply, String> {
                                let mut bytes = Vec::new();
                                Read::by_ref(&mut stream)
                                    .take(MAX_MESSAGE + 1)
                                    .read_to_end(&mut bytes)
                                    .map_err(|e| e.to_string())?;
                                if bytes.len() as u64 > MAX_MESSAGE {
                                    return Err("MCP request too large".into());
                                }
                                let envelope: Envelope =
                                    serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                                let (reply, receive) = mpsc::sync_channel(1);
                                send(Request { envelope, reply });
                                receive
                                    .recv_timeout(Duration::from_secs(95))
                                    .map_err(|_| "Tervy did not respond to MCP request".to_string())
                            })()
                            .unwrap_or_else(|error| Reply {
                                result: None,
                                error: Some(error),
                            });
                            if let Ok(bytes) = serde_json::to_vec(&response) {
                                let _ = stream.write_all(&bytes);
                            }
                            active_worker.fetch_sub(1, Ordering::AcqRel);
                        })
                        .is_err()
                    {
                        active.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            })?;
        Ok(Self {
            path,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.path);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}

pub fn meeting_summary(meeting: &crate::meetings::Meeting) -> Value {
    json!({
        "id": meeting.id,
        "title": meeting.title,
        "started_at": meeting.started_at,
        "duration_secs": meeting.duration_secs,
        "status": meeting.status,
        "revision": meeting.revision,
        "has_notes": !meeting.notes.is_empty(),
        "has_transcript": !meeting.transcript.is_empty(),
    })
}

pub fn template_summary(template: &crate::templates::Template) -> Value {
    json!({
        "id": template.id,
        "name": template.name,
        "scope": if template.project.is_some() { "project" } else { "all projects" },
        "placeholders": template.placeholders(),
        "revision": template.revision,
    })
}

pub fn template_detail(template: &crate::templates::Template) -> Value {
    let mut value = template_summary(template);
    value["body"] = json!(template.body);
    value
}

/// Comment text returned by read_todo, newest kept: with a 16 KiB body this
/// stays within the same tool-output budget as process output.
pub const MAX_TODO_COMMENT_BYTES: usize = 24 * 1024;

/// A todo for read_todo: comments newest-last, trimmed to the byte budget.
pub fn todo_detail(todo: &crate::todos::Todo) -> Value {
    let mut bytes = 0;
    let kept = todo
        .comments
        .iter()
        .rev()
        .take_while(|comment| {
            bytes += comment.body.len() + comment.author.len() + 64;
            bytes <= MAX_TODO_COMMENT_BYTES
        })
        .count();
    let mut value = serde_json::to_value(todo).unwrap_or(Value::Null);
    value["comments"] = json!(todo.comments[todo.comments.len() - kept..]);
    value["comments_omitted"] = json!(todo.comments.len() - kept);
    value
}

/// A short acknowledgement for writes, so a large todo never makes a saved
/// change look like a failure (and invite a duplicate retry).
pub fn todo_ack(todo: &crate::todos::Todo) -> Value {
    json!({
        "id": todo.id,
        "title": todo.title,
        "status": todo.status,
        "revision": todo.revision,
        "blocked_by": todo.blocked_by,
        "open_blockers": todo.open_blockers,
        "comment_count": todo.comments.len(),
    })
}

pub fn meeting_detail(meeting: &crate::meetings::Meeting) -> Value {
    json!({
        "id": meeting.id,
        "title": meeting.title,
        "started_at": meeting.started_at,
        "duration_secs": meeting.duration_secs,
        "status": meeting.status,
        "revision": meeting.revision,
        "notes": meeting.notes,
        "has_transcript": !meeting.transcript.is_empty(),
    })
}

fn tools(read_only: bool) -> Vec<Value> {
    let mut result = vec![
        tool(
            "list_skills",
            "List editable global agent skills by source. Returns metadata and revision, not full text.",
            json!({"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"offset":{"type":"integer","minimum":0}}),
            &[],
        ),
        tool(
            "read_skill",
            "Read a global agent skill's SKILL.md and file list.",
            json!({"id":{"type":"string"}}),
            &["id"],
        ),
        tool(
            "read_skill_file",
            "Read a text file inside a skill directory.",
            json!({"id":{"type":"string"},"path":{"type":"string"}}),
            &["id", "path"],
        ),
        tool(
            "list_notes",
            "Search scratchpad note titles and text. Returns titles and revisions.",
            json!({"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"offset":{"type":"integer","minimum":0}}),
            &[],
        ),
        tool(
            "read_note",
            "Read a scratchpad note by ID, including its full text and revision.",
            json!({"id":{"type":"string"}}),
            &["id"],
        ),
        tool(
            "list_meetings",
            "Search meeting titles and notes. Returns metadata and revisions, not full notes or audio paths.",
            json!({"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"offset":{"type":"integer","minimum":0}}),
            &[],
        ),
        tool(
            "read_meeting",
            "Read meeting notes and metadata by ID. Does not return the transcript or audio.",
            json!({"id":{"type":"string"}}),
            &["id"],
        ),
    ];
    result.push(tool(
        "list_templates",
        "List the user's prompt templates available in this project: id, name, scope and {{placeholder}} names. Optional query matches name and text.",
        json!({"query":{"type":"string"}}),
        &[],
    ));
    result.push(tool(
        "read_template",
        "Read a prompt template's text. Placeholders are written {{name}}; fill them yourself when you use it.",
        json!({"id":{"type":"string"}}),
        &["id"],
    ));
    result.push(tool(
        "list_todos",
        "List your Tervy project's todos (shared with the user and other agents), open work first: id, title, status, revision, blocked_by and open_blockers (blockers not done yet). A todo is ready when it is todo or in_progress with no open blockers. Optional status filter and title/body query; pages of up to 100 with total and next_offset.",
        json!({"status":{"type":"string","enum":["todo","in_progress","blocked","done"]},"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"offset":{"type":"integer","minimum":0}}),
        &[],
    ));
    result.push(tool(
        "read_todo",
        "Read a todo with its description, blockers, revision and comments (newest kept; comments_omitted counts older ones left out).",
        json!({"id":{"type":"string"}}),
        &["id"],
    ));
    result.push(tool(
        "list_processes",
        "List the configured processes of your Tervy project (dev servers, queues, watchers) with status, last exit code and whether a restart is scheduled. Use the id with the other process tools.",
        json!({}),
        &[],
    ));
    result.push(tool(
        "read_process_output",
        "Read recent output of one of your project's processes as plain text, newest last. Optional filter keeps only lines containing it (case-insensitive). Includes output from before a restart; restarts appear as '── restarted after exit N ──' lines.",
        json!({"process":{"type":"string","description":"Process id or name from list_processes"},"lines":{"type":"integer","minimum":1,"maximum":MAX_OUTPUT_LINES},"filter":{"type":"string"}}),
        &["process"],
    ));
    if !read_only {
        for (name, verb) in [
            ("start_process", "Start a stopped process"),
            (
                "restart_process",
                "Restart a process (stop, then start; starts it if stopped)",
            ),
            ("stop_process", "Stop a running process"),
        ] {
            result.push(tool(
                name,
                &format!("{verb} in your Tervy project. Returns once requested; check list_processes for the new status. The user sees a notice in Tervy for every process you control."),
                json!({"process":{"type":"string","description":"Process id or name from list_processes"}}),
                &["process"],
            ));
        }
        result.push(tool(
            "set_timer",
            "Schedule a message to be typed into your own Tervy session later, as if the user sent it: a reminder to check on something, or a periodic task. delay_minutes (0–1440) before the first send; it is always delivered once you have finished your turn, never while you are working or waiting for approval. every_minutes (5–1440) repeats it. At most 10 timers an hour. The user is told about every timer you set and can cancel it. Timers end when Tervy quits.",
            json!({"message":{"type":"string"},"delay_minutes":{"type":"integer","minimum":0,"maximum":crate::timers::MAX_DELAY_MINUTES},"when_idle":{"type":"boolean"},"every_minutes":{"type":"integer","minimum":crate::timers::MIN_REPEAT_MINUTES,"maximum":crate::timers::MAX_DELAY_MINUTES}}),
            &["message", "delay_minutes"],
        ));
        result.push(tool(
            "list_timers",
            "List the timers scheduled on your own session: id, message, when, and who set it.",
            json!({}),
            &[],
        ));
        result.push(tool(
            "cancel_timer",
            "Cancel one of the timers on your own session by id.",
            json!({"id":{"type":"integer","minimum":1}}),
            &["id"],
        ));
        result.push(tool(
            "write_todo",
            "Create a todo (title required) or update one (id and expected_revision from list_todos/read_todo required; fields you leave out keep their value). status: todo, in_progress, blocked (waiting on something outside the list), done. blocked_by: IDs of this project's todos that must be done first; replaces the whole list. Set in_progress when you start a todo and done when you finish it.",
            json!({"id":{"type":"string"},"expected_revision":{"type":"integer","minimum":1},"title":{"type":"string"},"body":{"type":"string"},"status":{"type":"string","enum":["todo","in_progress","blocked","done"]},"blocked_by":{"type":"array","items":{"type":"string"},"maxItems":crate::todos::MAX_BLOCKERS}}),
            &[],
        ));
        result.push(tool(
            "comment_todo",
            "Add a comment to a todo, signed with your agent name: progress or findings for the user and other agents, who see it when they open the todo. The user is not notified, so ask questions in your conversation instead. Needs no revision.",
            json!({"id":{"type":"string"},"body":{"type":"string"}}),
            &["id", "body"],
        ));
        result.push(tool("write_note", "Create or update a scratchpad note. Updates require id and expected_revision from read_note.", json!({"id":{"type":"string"},"title":{"type":"string"},"body":{"type":"string"},"expected_revision":{"type":"integer","minimum":1}}), &["title","body"]));
        result.push(tool(
            "delete_note",
            "Delete a scratchpad note after user confirmation. Requires the current revision.",
            json!({"id":{"type":"string"},"revision":{"type":"integer","minimum":1}}),
            &["id", "revision"],
        ));
        result.push(tool("write_skill", "Create or update a user-owned global skill. Supply source, folder name, full SKILL.md content, and for updates id and expected_revision from read_skill.", json!({"id":{"type":"string"},"source":{"type":"string","enum":["claude","codex","shared","gemini","opencode"]},"name":{"type":"string"},"content":{"type":"string"},"expected_revision":{"type":"string"}}), &["source","name","content"]));
        result.push(tool("write_skill_file", "Create or update a text supporting file in a user-owned skill. Existing files require expected_revision from read_skill_file.", json!({"id":{"type":"string"},"path":{"type":"string"},"content":{"type":"string"},"expected_revision":{"type":"string"}}), &["id","path","content"]));
        result.push(tool(
            "delete_skill",
            "Request deletion of a user-owned skill directory. Tervy asks the user to confirm it.",
            json!({"id":{"type":"string"},"revision":{"type":"string"}}),
            &["id", "revision"],
        ));
        result.push(tool(
            "edit_meeting",
            "Update a meeting title and/or Markdown notes. Supply expected_revision from read_meeting; the update fails if the meeting changed.",
            json!({"id":{"type":"string"},"expected_revision":{"type":"integer","minimum":1},"title":{"type":"string"},"notes":{"type":"string"}}),
            &["id", "expected_revision"],
        ));
    }
    result
}

fn call(operation: Operation) -> Reply {
    let result = (|| -> Result<Reply, String> {
        let envelope = Envelope {
            agent_id: std::env::var("TERVY_AGENT_ID").map_err(|_| "Missing agent identity")?,
            launch: std::env::var("TERVY_LAUNCH_ID")
                .map_err(|_| "Missing launch identity")?
                .parse()
                .map_err(|_| "Invalid launch identity")?,
            token: std::env::var("TERVY_HOOK_TOKEN").map_err(|_| "Missing agent token")?,
            operation,
        };
        let path = std::env::var_os("TERVY_MCP_SOCKET").ok_or("Missing Tervy MCP socket")?;
        let mut stream = UnixStream::connect(Path::new(&path)).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(100)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        stream
            .write_all(&serde_json::to_vec(&envelope).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        stream
            .shutdown(std::net::Shutdown::Write)
            .map_err(|e| e.to_string())?;
        let mut response = Vec::new();
        stream
            .take(MAX_MESSAGE + 1)
            .read_to_end(&mut response)
            .map_err(|e| e.to_string())?;
        if response.len() as u64 > MAX_MESSAGE {
            return Err("Tervy MCP reply too large".into());
        }
        serde_json::from_slice(&response).map_err(|e| e.to_string())
    })();
    result.unwrap_or_else(|error| Reply {
        result: None,
        error: Some(error),
    })
}

/// Invoked before GUI startup as `tervy mcp`. Stdout is reserved for JSON-RPC.
pub fn run_stdio() {
    let read_only = std::env::args().any(|argument| argument == "--read-only")
        || std::env::var("TERVY_MCP_ROLE").as_deref() == Ok("read");
    let stdin = io::stdin();
    let mut stdin = stdin.lock();
    let mut stdout = io::stdout().lock();
    while let Ok(Some(line)) = read_bounded_line(&mut stdin) {
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id") else {
            continue;
        };
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let response = match method {
            "initialize" => {
                let requested = message
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let version = if ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"]
                    .contains(&requested)
                {
                    requested
                } else {
                    "2025-11-25"
                };
                json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"tervy","version":env!("CARGO_PKG_VERSION")}}})
            }
            "ping" => json!({"jsonrpc":"2.0","id":id,"result":{}}),
            "tools/list" => json!({"jsonrpc":"2.0","id":id,"result":{"tools":tools(read_only)}}),
            "tools/call" => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                // write_todo reports the exact problem, so an agent can fix
                // its call; other tools keep their fixed messages.
                let operation: Result<Operation, String> = if name == "write_todo" && !read_only {
                    serde_json::from_value::<crate::todos::Write>(args.clone())
                        .map_err(|error| format!("Invalid todo input: {error}"))
                        .and_then(|write| {
                            write.validate()?;
                            Ok(Operation::WriteTodo { write })
                        })
                } else {
                    match name {
                        "list_skills" => Ok(Operation::ListSkills {
                            query: args
                                .get("query")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            limit: args
                                .get("limit")
                                .and_then(Value::as_u64)
                                .unwrap_or(50)
                                .clamp(1, 100) as usize,
                            offset: args
                                .get("offset")
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                                .min(100_000) as usize,
                        }),
                        "read_skill" => args
                            .get("id")
                            .and_then(Value::as_str)
                            .map(|id| Operation::ReadSkill { id: id.into() })
                            .ok_or("Missing skill ID"),
                        "read_skill_file" => match (
                            args.get("id").and_then(Value::as_str),
                            args.get("path").and_then(Value::as_str),
                        ) {
                            (Some(id), Some(path)) => Ok(Operation::ReadSkillFile {
                                id: id.into(),
                                path: path.into(),
                            }),
                            _ => Err("Missing skill ID or file path"),
                        },
                        "write_skill" if !read_only => {
                            serde_json::from_value::<crate::skills::Write>(args)
                                .map(|write| Operation::WriteSkill { write })
                                .map_err(|_| "Invalid skill input")
                        }
                        "write_skill_file" if !read_only => {
                            serde_json::from_value::<crate::skills::FileWrite>(args)
                                .map(|write| Operation::WriteSkillFile { write })
                                .map_err(|_| "Invalid skill file input")
                        }
                        "delete_skill" if !read_only => match (
                            args.get("id").and_then(Value::as_str),
                            args.get("revision").and_then(Value::as_str),
                        ) {
                            (Some(id), Some(revision)) => Ok(Operation::DeleteSkill {
                                id: id.into(),
                                revision: revision.into(),
                            }),
                            _ => Err("Missing skill ID or revision"),
                        },
                        "list_notes" => Ok(Operation::ListNotes {
                            query: args
                                .get("query")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            limit: args
                                .get("limit")
                                .and_then(Value::as_u64)
                                .unwrap_or(50)
                                .clamp(1, 100) as usize,
                            offset: args
                                .get("offset")
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                                .min(100_000) as usize,
                        }),
                        "read_note" => args
                            .get("id")
                            .and_then(Value::as_str)
                            .map(|id| Operation::ReadNote { id: id.into() })
                            .ok_or("Missing note ID"),
                        "write_note" if !read_only => {
                            serde_json::from_value::<crate::notes::Write>(args)
                                .map(|write| Operation::WriteNote { write })
                                .map_err(|_| "Invalid note input")
                        }
                        "delete_note" if !read_only => match (
                            args.get("id").and_then(Value::as_str),
                            args.get("revision").and_then(Value::as_i64),
                        ) {
                            (Some(id), Some(revision)) => Ok(Operation::DeleteNote {
                                id: id.into(),
                                revision,
                            }),
                            _ => Err("Missing note ID or revision"),
                        },
                        "list_meetings" => Ok(Operation::ListMeetings {
                            query: args
                                .get("query")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            limit: args
                                .get("limit")
                                .and_then(Value::as_u64)
                                .unwrap_or(50)
                                .clamp(1, 100) as usize,
                            offset: args
                                .get("offset")
                                .and_then(Value::as_u64)
                                .unwrap_or(0)
                                .min(100_000) as usize,
                        }),
                        "read_meeting" => args
                            .get("id")
                            .and_then(Value::as_str)
                            .map(|id| Operation::ReadMeeting { id: id.to_string() })
                            .ok_or("Missing meeting ID"),
                        "edit_meeting" if !read_only => serde_json::from_value::<MeetingEdit>(args)
                            .map_err(|_| "Invalid meeting edit input")
                            .and_then(|edit| {
                                edit.validate().map_err(|_| "Invalid meeting edit input")?;
                                Ok(Operation::EditMeeting { edit })
                            }),
                        "list_todos" => {
                            let status = args.get("status").and_then(Value::as_str);
                            match status.map(crate::todos::Status::parse) {
                                Some(None) => Err("Unknown todo status"),
                                parsed => Ok(Operation::ListTodos {
                                    status: parsed.flatten(),
                                    limit: args
                                        .get("limit")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(50)
                                        .clamp(1, 100)
                                        as usize,
                                    offset: args
                                        .get("offset")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(0)
                                        .min(crate::todos::MAX_TODOS as u64)
                                        as usize,
                                    query: args
                                        .get("query")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .chars()
                                        .take(200)
                                        .collect(),
                                }),
                            }
                        }
                        "set_timer" if !read_only => {
                            match (
                                args.get("message").and_then(Value::as_str),
                                args.get("delay_minutes").and_then(Value::as_u64),
                            ) {
                                (Some(message), Some(delay)) => Ok(Operation::SetTimer {
                                    request: crate::timers::Request {
                                        message: message.into(),
                                        delay_minutes: delay,
                                        when_idle: args
                                            .get("when_idle")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false),
                                        every_minutes: args
                                            .get("every_minutes")
                                            .and_then(Value::as_u64),
                                    },
                                }),
                                _ => Err("Missing message or delay_minutes"),
                            }
                        }
                        "list_timers" if !read_only => Ok(Operation::ListTimers),
                        "cancel_timer" if !read_only => args
                            .get("id")
                            .and_then(Value::as_u64)
                            .map(|id| Operation::CancelTimer { id })
                            .ok_or("Missing timer ID"),
                        "list_templates" => Ok(Operation::ListTemplates {
                            query: args
                                .get("query")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .chars()
                                .take(200)
                                .collect(),
                        }),
                        "read_template" => args
                            .get("id")
                            .and_then(Value::as_str)
                            .map(|id| Operation::ReadTemplate { id: id.into() })
                            .ok_or("Missing template ID"),
                        "read_todo" => args
                            .get("id")
                            .and_then(Value::as_str)
                            .map(|id| Operation::ReadTodo { id: id.into() })
                            .ok_or("Missing todo ID"),
                        "comment_todo" if !read_only => match (
                            args.get("id").and_then(Value::as_str),
                            args.get("body").and_then(Value::as_str),
                        ) {
                            (Some(id), Some(body)) => Ok(Operation::CommentTodo {
                                id: id.into(),
                                body: body.into(),
                            }),
                            _ => Err("Missing todo ID or comment"),
                        },
                        "list_processes" => Ok(Operation::ListProcesses),
                        "read_process_output" => {
                            match args.get("process").and_then(Value::as_str) {
                                Some(process) => Ok(Operation::ReadProcessOutput {
                                    process: process.into(),
                                    lines: args
                                        .get("lines")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(200)
                                        .clamp(1, MAX_OUTPUT_LINES as u64)
                                        as usize,
                                    filter: args
                                        .get("filter")
                                        .and_then(Value::as_str)
                                        .filter(|filter| !filter.is_empty())
                                        .map(|filter| filter.chars().take(200).collect()),
                                }),
                                None => Err("Missing process"),
                            }
                        }
                        "start_process" | "restart_process" | "stop_process" if !read_only => {
                            match args.get("process").and_then(Value::as_str) {
                                Some(process) => {
                                    let process = process.to_string();
                                    Ok(match name {
                                        "start_process" => Operation::StartProcess { process },
                                        "restart_process" => Operation::RestartProcess { process },
                                        _ => Operation::StopProcess { process },
                                    })
                                }
                                None => Err("Missing process"),
                            }
                        }
                        _ => Err("Unknown or unavailable tool"),
                    }
                    .map_err(str::to_owned)
                };
                let reply = operation.map(call).unwrap_or_else(|error| Reply {
                    result: None,
                    error: Some(error),
                });
                if let Some(error) = reply.error {
                    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":error}],"isError":true}})
                } else {
                    let content = reply.result.unwrap_or(Value::Null);
                    json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":content.to_string()}],"structuredContent":{"data":content}}})
                }
            }
            _ => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
            }
        };
        if serde_json::to_writer(&mut stdout, &response).is_err()
            || stdout.write_all(b"\n").is_err()
            || stdout.flush().is_err()
        {
            break;
        }
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let length = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |at| at + 1);
        if line.len() as u64 + length as u64 > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MCP message too large",
            ));
        }
        line.extend_from_slice(&available[..length]);
        reader.consume(length);
        if line.last() == Some(&b'\n') {
            return Ok(Some(line));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_exposes_only_reads_for_side_sessions() {
        let read: Vec<_> = tools(true)
            .into_iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        let write: Vec<_> = tools(false)
            .into_iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            read,
            [
                "list_skills",
                "read_skill",
                "read_skill_file",
                "list_notes",
                "read_note",
                "list_meetings",
                "read_meeting",
                "list_templates",
                "read_template",
                "list_todos",
                "read_todo",
                "list_processes",
                "read_process_output"
            ]
        );
        assert_eq!(
            write,
            [
                "list_skills",
                "read_skill",
                "read_skill_file",
                "list_notes",
                "read_note",
                "list_meetings",
                "read_meeting",
                "list_templates",
                "read_template",
                "list_todos",
                "read_todo",
                "list_processes",
                "read_process_output",
                "start_process",
                "restart_process",
                "stop_process",
                "set_timer",
                "list_timers",
                "cancel_timer",
                "write_todo",
                "comment_todo",
                "write_note",
                "delete_note",
                "write_skill",
                "write_skill_file",
                "delete_skill",
                "edit_meeting"
            ]
        );
    }

    #[test]
    fn meeting_edit_requires_a_current_revision_and_valid_content() {
        let id = uuid::Uuid::new_v4().to_string();
        let edit = MeetingEdit {
            id,
            expected_revision: 2,
            title: Some("Notes review".into()),
            notes: Some("## Decisions\n\nNone yet.".into()),
        };
        assert!(edit.validate().is_ok());
        assert!(
            MeetingEdit {
                expected_revision: 0,
                ..edit.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            MeetingEdit {
                title: None,
                notes: None,
                ..edit.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            MeetingEdit {
                title: Some("Bad\nTitle".into()),
                ..edit.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            MeetingEdit {
                notes: Some("x".repeat(MAX_MCP_NOTES + 1)),
                ..edit
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn bounded_stdio_lines_reject_large_inputs() {
        let data = b"{\"id\":1}\n{\"id\":2}\n";
        let mut input = io::BufReader::new(&data[..]);
        assert_eq!(
            read_bounded_line(&mut input).unwrap().unwrap(),
            b"{\"id\":1}\n"
        );
        assert_eq!(
            read_bounded_line(&mut input).unwrap().unwrap(),
            b"{\"id\":2}\n"
        );
        assert!(read_bounded_line(&mut input).unwrap().is_none());
        let large = vec![b'a'; MAX_MESSAGE as usize + 1];
        assert!(read_bounded_line(&mut io::BufReader::new(&large[..])).is_err());
    }

    #[test]
    fn local_socket_round_trips_one_request_and_reply() {
        // Unix socket paths are short on macOS; the process temp directory can
        // already consume the entire limit before the socket name is appended.
        let directory =
            PathBuf::from("/tmp").join(format!("tm-{}", &uuid::Uuid::new_v4().to_string()[..8]));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mcp.sock");
        let server = Server::bind(path.clone(), |request| {
            assert!(matches!(
                request.envelope.operation,
                Operation::ListNotes { .. }
            ));
            let _ = request.reply.send(Reply {
                result: Some(json!({"items":[]})),
                error: None,
            });
        })
        .unwrap();
        let mut stream = UnixStream::connect(&server.path).unwrap();
        stream
            .write_all(
                &serde_json::to_vec(&Envelope {
                    agent_id: uuid::Uuid::new_v4().to_string(),
                    launch: 1,
                    token: "token".into(),
                    operation: Operation::ListNotes {
                        query: "".into(),
                        limit: 10,
                        offset: 0,
                    },
                })
                .unwrap(),
            )
            .unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        let reply: Reply = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply.result.unwrap()["items"], json!([]));
        drop(server);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
