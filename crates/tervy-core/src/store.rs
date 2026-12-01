//! The supervisor is the sole owner/writer of this connection. Ledger writes
//! precede Running; records are removed only after verified session emptiness.
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::time::Duration;
use tervy_term::kill::{OwnedSession, ProcessIdentity};

#[derive(Clone, Debug)]
pub struct Orphan {
    pub session: OwnedSession,
    pub owner: String,
    pub members: usize,
}
pub struct Store {
    connection: Connection,
}
fn unix_now() -> Result<i64, String> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs() as i64)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, String> {
        let connection = Connection::open(path).map_err(|e| e.to_string())?;
        connection
            .busy_timeout(Duration::from_millis(250))
            .map_err(|e| e.to_string())?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| e.to_string())?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|e| e.to_string())?;
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|e| e.to_string())?;
        if version > 8 {
            return Err("state.db was created by a newer Tervy; refusing to change it".into());
        }
        if version == 0 {
            connection.execute_batch("BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS session_ledger (sid INTEGER PRIMARY KEY, leader_started_at INTEGER NOT NULL, launch_id TEXT NOT NULL, owner TEXT NOT NULL); PRAGMA user_version=1; COMMIT;").map_err(|e|e.to_string())?;
        }
        if version < 2 {
            connection.execute_batch("BEGIN IMMEDIATE; CREATE TABLE agents (id TEXT PRIMARY KEY, record TEXT NOT NULL); CREATE TABLE ui_state (id INTEGER PRIMARY KEY CHECK(id=1), layout TEXT NOT NULL); PRAGMA user_version=2; COMMIT;").map_err(|e|e.to_string())?;
        }
        if version < 3 {
            connection.execute_batch("BEGIN IMMEDIATE; CREATE TABLE prompts (id TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL, revision INTEGER NOT NULL, updated_at INTEGER NOT NULL); CREATE INDEX prompts_recent ON prompts(updated_at DESC, id); PRAGMA user_version=3; COMMIT;").map_err(|e|e.to_string())?;
        }
        if version < 4 {
            connection.execute_batch("BEGIN IMMEDIATE; CREATE TABLE meetings (id TEXT PRIMARY KEY, started_at INTEGER NOT NULL, record TEXT NOT NULL); CREATE INDEX meetings_recent ON meetings(started_at DESC, id); PRAGMA user_version=4; COMMIT;").map_err(|e|e.to_string())?;
        }
        if version < 5 {
            let prompt_count: i64 = connection
                .query_row("SELECT COUNT(*) FROM prompts", [], |row| row.get(0))
                .map_err(|e| e.to_string())?;
            if prompt_count > 0 && path != Path::new(":memory:") {
                let backup = path.with_file_name("state.prompts-before-skills.db");
                if !backup.exists() {
                    connection
                        .execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()])
                        .map_err(|e| {
                            format!("Cannot back up old prompts before removing them: {e}")
                        })?;
                }
            }
            connection
                .execute_batch(
                    "BEGIN IMMEDIATE; DROP TABLE prompts; PRAGMA user_version=5; COMMIT;",
                )
                .map_err(|e| e.to_string())?;
        }
        if version < 6 {
            connection.execute_batch("BEGIN IMMEDIATE; CREATE TABLE notes (id TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL, revision INTEGER NOT NULL, updated_at INTEGER NOT NULL); CREATE INDEX notes_recent ON notes(updated_at DESC, id); PRAGMA user_version=6; COMMIT;").map_err(|e| e.to_string())?;
        }
        if version < 7 {
            // blocked_by is a JSON array of todo IDs in the same project.
            connection.execute_batch("BEGIN IMMEDIATE; CREATE TABLE todos (id TEXT PRIMARY KEY, project TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, status TEXT NOT NULL, blocked_by TEXT NOT NULL, revision INTEGER NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL); CREATE INDEX todos_project ON todos(project, updated_at DESC); CREATE TABLE todo_comments (id TEXT PRIMARY KEY, todo_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE, author TEXT NOT NULL, body TEXT NOT NULL, created_at INTEGER NOT NULL); CREATE INDEX todo_comments_todo ON todo_comments(todo_id, created_at); PRAGMA user_version=7; COMMIT;").map_err(|e| e.to_string())?;
        }
        if version < 8 {
            // project NULL: a template for every project.
            connection.execute_batch("BEGIN IMMEDIATE; CREATE TABLE templates (id TEXT PRIMARY KEY, project TEXT, name TEXT NOT NULL, body TEXT NOT NULL, revision INTEGER NOT NULL, updated_at INTEGER NOT NULL); PRAGMA user_version=8; COMMIT;").map_err(|e| e.to_string())?;
        }
        Ok(Self { connection })
    }
    pub fn save_meeting(&self, meeting: &mut crate::meetings::Meeting) -> Result<(), String> {
        meeting.revision = self
            .meeting(&meeting.id)?
            .map(|previous| previous.revision.saturating_add(1))
            .unwrap_or(1);
        let record = serde_json::to_string(meeting).map_err(|e| e.to_string())?;
        self.connection.execute("INSERT INTO meetings(id,started_at,record) VALUES (?1,?2,?3) ON CONFLICT(id) DO UPDATE SET record=excluded.record", params![meeting.id, meeting.started_at, record]).map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn meetings(&self) -> Result<Vec<crate::meetings::Meeting>, String> {
        let mut statement = self
            .connection
            .prepare("SELECT record FROM meetings ORDER BY started_at DESC,id")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.map(|row| {
            row.map_err(|e| e.to_string())
                .and_then(|record| serde_json::from_str(&record).map_err(|e| e.to_string()))
        })
        .collect()
    }
    pub fn meeting(&self, id: &str) -> Result<Option<crate::meetings::Meeting>, String> {
        let record: Option<String> = self
            .connection
            .query_row("SELECT record FROM meetings WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        record
            .map(|value| serde_json::from_str(&value).map_err(|e| e.to_string()))
            .transpose()
    }
    pub fn delete_meeting(&self, id: &str) -> Result<(), String> {
        self.connection
            .execute("DELETE FROM meetings WHERE id=?1", [id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn list_notes(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::notes::Summary>, String> {
        let limit = limit.clamp(1, 100);
        let offset = offset.min(100_000);
        let query = query.trim();
        let mut statement = self.connection.prepare("SELECT id,title,revision,updated_at FROM notes WHERE (?1='' OR instr(lower(title),lower(?1))>0 OR instr(lower(body),lower(?1))>0) ORDER BY updated_at DESC,id LIMIT ?2 OFFSET ?3").map_err(|e|e.to_string())?;
        let rows = statement
            .query_map(params![query, limit as i64, offset as i64], |row| {
                Ok(crate::notes::Summary {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    revision: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.map(|row| row.map_err(|e| e.to_string())).collect()
    }
    pub fn read_note(&self, id: &str) -> Result<Option<crate::notes::Note>, String> {
        self.connection
            .query_row(
                "SELECT id,title,body,revision,updated_at FROM notes WHERE id=?1",
                [id],
                |row| {
                    Ok(crate::notes::Note {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        body: row.get(2)?,
                        revision: row.get(3)?,
                        updated_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(|e| e.to_string())
    }
    pub fn write_note(&self, write: &crate::notes::Write) -> Result<crate::notes::Note, String> {
        write.validate()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs() as i64;
        let id = if let Some(id) = &write.id {
            let affected = self.connection.execute("UPDATE notes SET title=?1,body=?2,revision=revision+1,updated_at=?3 WHERE id=?4 AND revision=?5", params![write.title.trim(),write.body,now,id,write.expected_revision]).map_err(|e|e.to_string())?;
            if affected == 0 {
                return Err("Note changed or was deleted; reload before saving".into());
            }
            id.clone()
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            self.connection
                .execute(
                    "INSERT INTO notes(id,title,body,revision,updated_at) VALUES (?1,?2,?3,1,?4)",
                    params![id, write.title.trim(), write.body, now],
                )
                .map_err(|e| e.to_string())?;
            id
        };
        self.read_note(&id)?
            .ok_or("Saved note could not be read".into())
    }
    pub fn delete_note(&self, id: &str, revision: i64) -> Result<(), String> {
        crate::notes::validate_delete(id, revision)?;
        let affected = self
            .connection
            .execute(
                "DELETE FROM notes WHERE id=?1 AND revision=?2",
                params![id, revision],
            )
            .map_err(|e| e.to_string())?;
        if affected == 0 {
            return Err("Note changed or was deleted; reload before deleting".into());
        }
        Ok(())
    }
    /// Every todo of a project as (id, status, blocked_by), for open-blocker
    /// and cycle checks.
    fn todo_graph(
        &self,
        project: &str,
    ) -> Result<std::collections::HashMap<String, (crate::todos::Status, Vec<String>)>, String>
    {
        let mut statement = self
            .connection
            .prepare("SELECT id,status,blocked_by FROM todos WHERE project=?1")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([project], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        rows.map(|row| {
            let (id, status, blocked_by) = row.map_err(|e| e.to_string())?;
            let status = crate::todos::Status::parse(&status).ok_or("Corrupt todo status")?;
            let blocked_by = serde_json::from_str(&blocked_by).map_err(|e| e.to_string())?;
            Ok((id, (status, blocked_by)))
        })
        .collect()
    }
    fn open_blockers(
        graph: &std::collections::HashMap<String, (crate::todos::Status, Vec<String>)>,
        blocked_by: &[String],
    ) -> Vec<String> {
        blocked_by
            .iter()
            .filter(|id| {
                graph
                    .get(*id)
                    .is_some_and(|(status, _)| *status != crate::todos::Status::Done)
            })
            .cloned()
            .collect()
    }
    /// Todos of a project, optionally one status and a case-insensitive
    /// title/body query. Open work first (in progress, to do, blocked), then
    /// done; newest change first within each.
    pub fn list_todos(
        &self,
        project: &str,
        status: Option<crate::todos::Status>,
        query: &str,
    ) -> Result<Vec<crate::todos::Summary>, String> {
        let graph = self.todo_graph(project)?;
        let mut statement = self.connection.prepare("SELECT t.id,t.title,t.status,t.blocked_by,t.revision,t.updated_at,(SELECT COUNT(*) FROM todo_comments c WHERE c.todo_id=t.id) FROM todos t WHERE t.project=?1 AND (?2='' OR t.status=?2) AND (?3='' OR instr(lower(t.title),lower(?3))>0 OR instr(lower(t.body),lower(?3))>0) ORDER BY CASE t.status WHEN 'in_progress' THEN 0 WHEN 'todo' THEN 1 WHEN 'blocked' THEN 2 ELSE 3 END, t.updated_at DESC, t.id LIMIT ?4").map_err(|e| e.to_string())?;
        let rows = statement
            .query_map(
                params![
                    project,
                    status.map_or("", crate::todos::Status::as_str),
                    query,
                    crate::todos::MAX_TODOS as i64
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                    ))
                },
            )
            .map_err(|e| e.to_string())?;
        rows.map(|row| {
            let (id, title, status, blocked_by, revision, updated_at, comments) =
                row.map_err(|e| e.to_string())?;
            let blocked_by: Vec<String> =
                serde_json::from_str(&blocked_by).map_err(|e| e.to_string())?;
            Ok(crate::todos::Summary {
                open_blockers: Self::open_blockers(&graph, &blocked_by),
                id,
                title,
                status: crate::todos::Status::parse(&status).ok_or("Corrupt todo status")?,
                blocked_by,
                comment_count: comments as usize,
                revision,
                updated_at,
            })
        })
        .collect()
    }
    pub fn read_todo(&self, project: &str, id: &str) -> Result<Option<crate::todos::Todo>, String> {
        let row = self
            .connection
            .query_row(
                "SELECT title,body,status,blocked_by,revision,created_at,updated_at FROM todos WHERE id=?1 AND project=?2",
                params![id, project],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((title, body, status, blocked_by, revision, created_at, updated_at)) = row else {
            return Ok(None);
        };
        let blocked_by: Vec<String> =
            serde_json::from_str(&blocked_by).map_err(|e| e.to_string())?;
        let graph = self.todo_graph(project)?;
        let mut statement = self
            .connection
            .prepare("SELECT id,author,body,created_at FROM todo_comments WHERE todo_id=?1 ORDER BY created_at, rowid")
            .map_err(|e| e.to_string())?;
        let comments = statement
            .query_map([id], |row| {
                Ok(crate::todos::Comment {
                    id: row.get(0)?,
                    author: row.get(1)?,
                    body: row.get(2)?,
                    created_at: row.get(3)?,
                })
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(Some(crate::todos::Todo {
            id: id.to_owned(),
            project: project.to_owned(),
            title,
            body,
            status: crate::todos::Status::parse(&status).ok_or("Corrupt todo status")?,
            open_blockers: Self::open_blockers(&graph, &blocked_by),
            blocked_by,
            revision,
            created_at,
            updated_at,
            comments,
        }))
    }
    pub fn write_todo(
        &self,
        project: &str,
        write: &crate::todos::Write,
    ) -> Result<crate::todos::Todo, String> {
        write.validate()?;
        let now = unix_now()?;
        let graph = self.todo_graph(project)?;
        let existing = match &write.id {
            Some(id) => Some(
                self.read_todo(project, id)?
                    .ok_or("Todo not found in this project")?,
            ),
            None => None,
        };
        if existing.is_none() && graph.len() >= crate::todos::MAX_TODOS {
            return Err(format!(
                "A project can hold at most {} todos; delete done ones first",
                crate::todos::MAX_TODOS
            ));
        }
        let id = write
            .id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut blocked_by = write
            .blocked_by
            .clone()
            .or_else(|| existing.as_ref().map(|todo| todo.blocked_by.clone()))
            .unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        blocked_by.retain(|blocker| seen.insert(blocker.clone()));
        if write.blocked_by.is_some() {
            if let Some(missing) = blocked_by
                .iter()
                .find(|blocker| !graph.contains_key(*blocker))
            {
                return Err(format!("blocked_by: no todo {missing} in this project"));
            }
            let edges = graph
                .iter()
                .map(|(id, (_, blockers))| (id.clone(), blockers.clone()))
                .collect();
            if crate::todos::creates_cycle(&id, &blocked_by, &edges) {
                return Err("blocked_by would make todos wait on each other in a cycle".into());
            }
        }
        let title = write
            .title
            .as_deref()
            .map(str::trim)
            .or(existing.as_ref().map(|todo| todo.title.as_str()))
            .unwrap_or_default()
            .to_owned();
        let body = write
            .body
            .clone()
            .or_else(|| existing.as_ref().map(|todo| todo.body.clone()))
            .unwrap_or_default();
        let status = write
            .status
            .or(existing.as_ref().map(|todo| todo.status))
            .unwrap_or(crate::todos::Status::Todo);
        let blocked_json = serde_json::to_string(&blocked_by).map_err(|e| e.to_string())?;
        if existing.is_some() {
            let affected = self.connection.execute("UPDATE todos SET title=?1,body=?2,status=?3,blocked_by=?4,revision=revision+1,updated_at=?5 WHERE id=?6 AND project=?7 AND revision=?8", params![title, body, status.as_str(), blocked_json, now, id, project, write.expected_revision]).map_err(|e| e.to_string())?;
            if affected == 0 {
                return Err("Todo changed since you read it; read it again before saving".into());
            }
        } else {
            self.connection.execute("INSERT INTO todos(id,project,title,body,status,blocked_by,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,1,?7,?7)", params![id, project, title, body, status.as_str(), blocked_json, now]).map_err(|e| e.to_string())?;
        }
        self.read_todo(project, &id)?
            .ok_or("Saved todo could not be read".into())
    }
    pub fn comment_todo(
        &self,
        project: &str,
        id: &str,
        author: &str,
        body: &str,
    ) -> Result<crate::todos::Todo, String> {
        crate::todos::validate_comment(body)?;
        let count: i64 = self
            .connection
            .query_row(
                "SELECT COUNT(*) FROM todo_comments c JOIN todos t ON t.id=c.todo_id WHERE t.id=?1 AND t.project=?2",
                params![id, project],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if self.read_todo(project, id)?.is_none() {
            return Err("Todo not found in this project".into());
        }
        if count as usize >= crate::todos::MAX_COMMENTS {
            return Err(format!(
                "A todo can hold at most {} comments",
                crate::todos::MAX_COMMENTS
            ));
        }
        let now = unix_now()?;
        let author: String = author
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect();
        self.connection
            .execute(
                "INSERT INTO todo_comments(id,todo_id,author,body,created_at) VALUES (?1,?2,?3,?4,?5)",
                params![uuid::Uuid::new_v4().to_string(), id, author, body.trim(), now],
            )
            .map_err(|e| e.to_string())?;
        self.connection
            .execute(
                "UPDATE todos SET updated_at=?1 WHERE id=?2",
                params![now, id],
            )
            .map_err(|e| e.to_string())?;
        self.read_todo(project, id)?
            .ok_or("Todo could not be read".into())
    }
    /// Delete a todo and drop it from others' `blocked_by` (bumping their
    /// revision, since their content changed).
    pub fn delete_todo(&self, project: &str, id: &str, revision: i64) -> Result<(), String> {
        let graph = self.todo_graph(project)?;
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        let affected = transaction
            .execute(
                "DELETE FROM todos WHERE id=?1 AND project=?2 AND revision=?3",
                params![id, project, revision],
            )
            .map_err(|e| e.to_string())?;
        if affected == 0 {
            return Err("Todo changed or was deleted; reload before deleting".into());
        }
        transaction
            .execute("DELETE FROM todo_comments WHERE todo_id=?1", [id])
            .map_err(|e| e.to_string())?;
        let now = unix_now()?;
        for (other, (_, blockers)) in &graph {
            if blockers.iter().any(|blocker| blocker == id) {
                let kept: Vec<_> = blockers.iter().filter(|b| *b != id).collect();
                transaction
                    .execute(
                        "UPDATE todos SET blocked_by=?1,revision=revision+1,updated_at=?2 WHERE id=?3",
                        params![serde_json::to_string(&kept).map_err(|e| e.to_string())?, now, other],
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
        transaction.commit().map_err(|e| e.to_string())
    }
    /// Every template, global ones first, then by name.
    pub fn list_templates(&self) -> Result<Vec<crate::templates::Template>, String> {
        let mut statement = self
            .connection
            .prepare("SELECT id,project,name,body,revision,updated_at FROM templates ORDER BY project IS NOT NULL, project, lower(name), id")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(crate::templates::Template {
                    id: row.get(0)?,
                    project: row.get(1)?,
                    name: row.get(2)?,
                    body: row.get(3)?,
                    revision: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }
    pub fn read_template(&self, id: &str) -> Result<Option<crate::templates::Template>, String> {
        Ok(self.list_templates()?.into_iter().find(|t| t.id == id))
    }
    pub fn write_template(
        &self,
        write: &crate::templates::Write,
    ) -> Result<crate::templates::Template, String> {
        write.validate()?;
        let now = unix_now()?;
        let project = write.project.as_deref().filter(|p| !p.is_empty());
        let id = if let Some(id) = &write.id {
            let affected = self.connection.execute("UPDATE templates SET project=?1,name=?2,body=?3,revision=revision+1,updated_at=?4 WHERE id=?5 AND revision=?6", params![project, write.name.trim(), write.body, now, id, write.expected_revision]).map_err(|e| e.to_string())?;
            if affected == 0 {
                return Err("Template changed or was deleted; reload before saving".into());
            }
            id.clone()
        } else {
            let count: i64 = self
                .connection
                .query_row("SELECT COUNT(*) FROM templates", [], |row| row.get(0))
                .map_err(|e| e.to_string())?;
            if count as usize >= crate::templates::MAX_TEMPLATES {
                return Err(format!(
                    "Tervy keeps at most {} templates",
                    crate::templates::MAX_TEMPLATES
                ));
            }
            let id = uuid::Uuid::new_v4().to_string();
            self.connection.execute("INSERT INTO templates(id,project,name,body,revision,updated_at) VALUES (?1,?2,?3,?4,1,?5)", params![id, project, write.name.trim(), write.body, now]).map_err(|e| e.to_string())?;
            id
        };
        self.read_template(&id)?
            .ok_or("Saved template could not be read".into())
    }
    pub fn delete_template(&self, id: &str, revision: i64) -> Result<(), String> {
        let affected = self
            .connection
            .execute(
                "DELETE FROM templates WHERE id=?1 AND revision=?2",
                params![id, revision],
            )
            .map_err(|e| e.to_string())?;
        if affected == 0 {
            return Err("Template changed or was deleted; reload before deleting".into());
        }
        Ok(())
    }
    pub fn save_agent(&self, record: &crate::agent::Record) -> Result<(), String> {
        let json = serde_json::to_string(record).map_err(|e| e.to_string())?;
        self.connection.execute("INSERT INTO agents(id,record) VALUES (?1,?2) ON CONFLICT(id) DO UPDATE SET record=excluded.record",params![record.id,json]).map_err(|e|e.to_string())?;
        Ok(())
    }
    pub fn delete_agent(&self, id: &str) -> Result<(), String> {
        self.connection
            .execute(
                "DELETE FROM agents WHERE id=?1 OR json_extract(record, '$.parent')=?1",
                [id],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn delete_project_agents(&self, project: &str) -> Result<(), String> {
        let records = self.agents()?;
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        for record in records
            .into_iter()
            .filter(|record| record.project == project)
        {
            transaction
                .execute("DELETE FROM agents WHERE id=?1", [&record.id])
                .map_err(|e| e.to_string())?;
        }
        transaction.commit().map_err(|e| e.to_string())
    }
    pub fn agents(&self) -> Result<Vec<crate::agent::Record>, String> {
        let mut statement = self
            .connection
            .prepare("SELECT record FROM agents ORDER BY rowid")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.map(|row| {
            serde_json::from_str(&row.map_err(|e| e.to_string())?).map_err(|e| e.to_string())
        })
        .collect()
    }
    pub fn save_layout(&self, layout: &crate::layout::Layout) -> Result<(), String> {
        let json = serde_json::to_string(layout).map_err(|e| e.to_string())?;
        self.connection.execute("INSERT INTO ui_state VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET layout=excluded.layout",params![json]).map_err(|e|e.to_string())?;
        Ok(())
    }
    pub fn layout(&self) -> Result<Option<crate::layout::Layout>, String> {
        use rusqlite::OptionalExtension;
        let json: Option<String> = self
            .connection
            .query_row("SELECT layout FROM ui_state WHERE id=1", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|e| e.to_string())?;
        json.map(|json| serde_json::from_str(&json).map_err(|e| e.to_string()))
            .transpose()
    }
    pub fn insert(&self, session: OwnedSession, launch: u64, owner: &str) -> Result<(), String> {
        self.connection
            .execute(
                "INSERT OR REPLACE INTO session_ledger VALUES (?1,?2,?3,?4)",
                params![
                    session.leader.pid,
                    i64::try_from(session.leader.started_us).map_err(|e| e.to_string())?,
                    launch.to_string(),
                    owner
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Read on the actor's connection so a failed journal insert can be retried
    /// without rewriting already persisted identities on each active scan.
    pub fn contains(&self, session: OwnedSession) -> Result<bool, String> {
        self.connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_ledger WHERE sid=?1 AND leader_started_at=?2)",
                params![
                    session.leader.pid,
                    i64::try_from(session.leader.started_us).map_err(|e| e.to_string())?
                ],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }
    pub fn remove(&self, session: OwnedSession) -> Result<(), String> {
        self.connection
            .execute(
                "DELETE FROM session_ledger WHERE sid=?1 AND leader_started_at=?2",
                params![
                    session.leader.pid,
                    i64::try_from(session.leader.started_us).map_err(|e| e.to_string())?
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub fn survivors(&self) -> Result<Vec<Orphan>, String> {
        let mut statement = self
            .connection
            .prepare("SELECT sid,leader_started_at,owner FROM session_ledger ORDER BY sid")
            .map_err(|e| e.to_string())?;
        let records = statement
            .query_map([], |row| {
                Ok((
                    OwnedSession {
                        leader: ProcessIdentity {
                            pid: row.get(0)?,
                            started_us: u64::try_from(row.get::<_, i64>(1)?).map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    1,
                                    rusqlite::types::Type::Integer,
                                    Box::new(error),
                                )
                            })?,
                        },
                    },
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut survivors = vec![];
        for record in records {
            let (session, owner) = record.map_err(|e| e.to_string())?;
            let members = session
                .members()
                .map_err(|e| format!("Cannot verify prior session: {e}"))?;
            if members.is_empty() {
                self.remove(session)?;
            } else {
                survivors.push(Orphan {
                    session,
                    owner,
                    members: members.len(),
                });
            }
        }
        Ok(survivors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrading_a_version_6_database_keeps_notes_and_adds_todos() {
        let path = std::env::temp_dir().join(format!("tervy-v6-{}.db", uuid::Uuid::new_v4()));
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch("CREATE TABLE session_ledger (sid INTEGER PRIMARY KEY, leader_started_at INTEGER NOT NULL, launch_id TEXT NOT NULL, owner TEXT NOT NULL); CREATE TABLE agents (id TEXT PRIMARY KEY, record TEXT NOT NULL); CREATE TABLE ui_state (id INTEGER PRIMARY KEY CHECK(id=1), layout TEXT NOT NULL); CREATE TABLE meetings (id TEXT PRIMARY KEY, started_at INTEGER NOT NULL, record TEXT NOT NULL); CREATE TABLE notes (id TEXT PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL, revision INTEGER NOT NULL, updated_at INTEGER NOT NULL); INSERT INTO notes VALUES ('11111111-1111-4111-8111-111111111111','Kept','Body',3,1); PRAGMA user_version=6;").unwrap();
        }
        let store = Store::open(&path).unwrap();
        let note = store
            .read_note("11111111-1111-4111-8111-111111111111")
            .unwrap()
            .unwrap();
        assert_eq!((note.title.as_str(), note.revision), ("Kept", 3));
        let todo = store
            .write_todo(
                "p",
                &crate::todos::Write {
                    title: Some("New".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        // Duplicate blockers collapse, keeping order.
        let other = store
            .write_todo(
                "p",
                &crate::todos::Write {
                    title: Some("Other".into()),
                    blocked_by: Some(vec![todo.id.clone(), todo.id.clone()]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(other.blocked_by, std::slice::from_ref(&todo.id));
        drop(store);
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }
    #[test]
    fn templates_persist_scope_and_reject_stale_edits() {
        use crate::templates::Write;
        let store = Store::open(Path::new(":memory:")).unwrap();
        let global = store
            .write_template(&Write {
                name: "Review".into(),
                body: "Review {{file}}".into(),
                ..Default::default()
            })
            .unwrap();
        let local = store
            .write_template(&Write {
                project: Some("p".into()),
                name: "Deploy".into(),
                body: "Deploy {{env}}".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(global.project, None);
        let listed = store.list_templates().unwrap();
        assert_eq!(listed[0].id, global.id, "global first");
        assert_eq!(listed[1].project.as_deref(), Some("p"));
        let moved = store
            .write_template(&Write {
                id: Some(local.id.clone()),
                project: None,
                name: "Deploy".into(),
                body: "Deploy {{env}} now".into(),
                expected_revision: Some(1),
            })
            .unwrap();
        assert_eq!((moved.revision, moved.project.as_deref()), (2, None));
        assert!(
            store
                .write_template(&Write {
                    id: Some(local.id.clone()),
                    name: "Late".into(),
                    body: "x".into(),
                    expected_revision: Some(1),
                    ..Default::default()
                })
                .is_err()
        );
        assert!(store.delete_template(&local.id, 1).is_err());
        store.delete_template(&local.id, 2).unwrap();
        assert!(store.read_template(&local.id).unwrap().is_none());
    }
    #[test]
    fn todos_are_per_project_revisioned_and_track_blockers() {
        use crate::todos::{Status, Write};
        let store = Store::open(Path::new(":memory:")).unwrap();
        let version: i64 = store
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 8);
        let create = |title: &str| Write {
            title: Some(title.into()),
            ..Default::default()
        };
        let schema = store.write_todo("p", &create("Write schema")).unwrap();
        assert_eq!((schema.revision, schema.status), (1, Status::Todo));
        let api = store
            .write_todo(
                "p",
                &Write {
                    blocked_by: Some(vec![schema.id.clone()]),
                    ..create("Build API")
                },
            )
            .unwrap();
        assert_eq!(api.open_blockers, std::slice::from_ref(&schema.id));
        let other = store.write_todo("q", &create("Elsewhere")).unwrap();
        // Blockers must live in the same project, and the graph stays acyclic.
        let error = store
            .write_todo(
                "p",
                &Write {
                    blocked_by: Some(vec![other.id.clone()]),
                    ..create("Cross")
                },
            )
            .unwrap_err();
        assert!(error.contains("no todo"), "{error}");
        let error = store
            .write_todo(
                "p",
                &Write {
                    id: Some(schema.id.clone()),
                    expected_revision: Some(1),
                    blocked_by: Some(vec![api.id.clone()]),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(error.contains("cycle"), "{error}");
        // Other projects cannot read or edit it.
        assert!(store.read_todo("q", &schema.id).unwrap().is_none());
        // Partial update keeps other fields; stale revisions are refused.
        let done = store
            .write_todo(
                "p",
                &Write {
                    id: Some(schema.id.clone()),
                    expected_revision: Some(1),
                    status: Some(Status::Done),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!((done.title.as_str(), done.revision), ("Write schema", 2));
        assert!(
            store
                .write_todo(
                    "p",
                    &Write {
                        id: Some(schema.id.clone()),
                        expected_revision: Some(1),
                        title: Some("Late".into()),
                        ..Default::default()
                    },
                )
                .unwrap_err()
                .contains("changed")
        );
        let listed = store.list_todos("p", None, "").unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].title, "Build API", "open work first");
        assert!(listed[0].open_blockers.is_empty() && listed[0].ready());
        assert_eq!(
            store.list_todos("p", Some(Status::Done), "").unwrap().len(),
            1
        );
        assert_eq!(store.list_todos("p", None, "SCHEMA").unwrap().len(), 1);
        // Comments append without a revision bump.
        let commented = store
            .comment_todo("p", &api.id, "Claude\u{7}", "Started on the routes")
            .unwrap();
        assert_eq!(commented.revision, api.revision);
        assert_eq!(commented.comments[0].author, "Claude");
        assert!(store.comment_todo("q", &api.id, "x", "nope").is_err());
        assert_eq!(store.list_todos("p", None, "").unwrap()[0].comment_count, 1);
        // Deleting a blocker removes it from dependents and bumps them.
        store.delete_todo("p", &schema.id, 2).unwrap();
        let api_after = store.read_todo("p", &api.id).unwrap().unwrap();
        assert!(api_after.blocked_by.is_empty());
        assert_eq!(api_after.revision, api.revision + 1);
        assert!(store.delete_todo("p", &api.id, 1).is_err(), "stale delete");
        store.delete_todo("p", &api.id, api_after.revision).unwrap();
        let comments: i64 = store
            .connection
            .query_row("SELECT COUNT(*) FROM todo_comments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(comments, 0);
    }
    #[test]
    fn notes_persist_and_reject_stale_edits() {
        let directory = std::env::temp_dir().join(format!("tervy-notes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("state.db");
        let store = Store::open(&path).unwrap();
        let note = store
            .write_note(&crate::notes::Write {
                id: None,
                title: "Scratchpad".into(),
                body: String::new(),
                expected_revision: None,
            })
            .unwrap();
        assert_eq!(note.revision, 1);
        let saved = store
            .write_note(&crate::notes::Write {
                id: Some(note.id.clone()),
                title: "Scratchpad".into(),
                body: "A shared idea".into(),
                expected_revision: Some(note.revision),
            })
            .unwrap();
        assert_eq!(saved.revision, 2);
        assert!(
            store
                .write_note(&crate::notes::Write {
                    id: Some(note.id.clone()),
                    title: "Stale".into(),
                    body: "Overwrite".into(),
                    expected_revision: Some(note.revision),
                })
                .is_err()
        );
        assert_eq!(store.list_notes("shared", 10, 0).unwrap()[0].id, note.id);
        assert!(store.delete_note(&note.id, note.revision).is_err());
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.read_note(&note.id).unwrap().unwrap().body,
            "A shared idea"
        );
        store.delete_note(&note.id, saved.revision).unwrap();
        assert!(store.read_note(&note.id).unwrap().is_none());
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn upgrade_removes_old_prompts_after_backing_up_database() {
        let directory =
            std::env::temp_dir().join(format!("tervy-prompt-upgrade-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("state.db");
        {
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection.execute_batch("CREATE TABLE prompts (id TEXT PRIMARY KEY, title TEXT, body TEXT, revision INTEGER, updated_at INTEGER); INSERT INTO prompts VALUES ('old','Old','Keep a backup',1,1); PRAGMA user_version=4;").unwrap();
        }
        let store = Store::open(&path).unwrap();
        let remaining: i64 = store
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='prompts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        let backup = directory.join("state.prompts-before-skills.db");
        let old = rusqlite::Connection::open(backup).unwrap();
        let body: String = old
            .query_row("SELECT body FROM prompts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(body, "Keep a backup");
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn migrates_and_drops_stale_birth_without_offering_unrelated_process() {
        let path = std::env::temp_dir().join(format!("tervy-ledger-{}.db", std::process::id()));
        let store = Store::open(&path).unwrap();
        let version: u32 = store
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 8);
        let current = ProcessIdentity::read(std::process::id() as i32).unwrap();
        // A stale record points at this live test process, but carries a
        // different birth time. Recovery must never offer it as an orphan.
        let stale = OwnedSession {
            leader: ProcessIdentity {
                started_us: current.started_us + 1,
                ..current
            },
        };
        store.insert(stale, 1, "stale").unwrap();
        assert!(store.survivors().unwrap().is_empty());
        assert_eq!(ProcessIdentity::read(current.pid).unwrap(), current);
        let count: u32 = store
            .connection
            .query_row("SELECT COUNT(*) FROM session_ledger", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        store
            .connection
            .pragma_update(None, "user_version", 9)
            .unwrap();
        drop(store);
        assert!(Store::open(&path).err().unwrap().contains("newer Tervy"));
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    #[test]
    fn meetings_survive_reopen_and_can_be_deleted() {
        let path = std::env::temp_dir().join(format!("tervy-meetings-{}.db", uuid::Uuid::new_v4()));
        let mut meeting = crate::meetings::Meeting::new(path.with_extension("audio"));
        {
            let store = Store::open(&path).unwrap();
            store.save_meeting(&mut meeting).unwrap();
        }
        {
            let store = Store::open(&path).unwrap();
            let saved = store.meeting(&meeting.id).unwrap().unwrap();
            assert_eq!(saved.audio_path, meeting.audio_path);
            assert_eq!(saved.microphone_path, meeting.microphone_path);
            assert_eq!(saved.status, crate::meetings::Status::Starting);
            assert_eq!(saved.revision, 1);
            let mut revised = saved.clone();
            revised.notes = "## Summary\n\nEdited.".into();
            store.save_meeting(&mut revised).unwrap();
            assert_eq!(revised.revision, 2);
            assert_eq!(store.meeting(&meeting.id).unwrap().unwrap().revision, 2);
            assert_eq!(store.meetings().unwrap().len(), 1);
            store.delete_meeting(&meeting.id).unwrap();
            assert!(store.meeting(&meeting.id).unwrap().is_none());
        }
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn migrates_v1_preserves_ledger_and_roundtrips_role_cwd_and_layout() {
        let path =
            std::env::temp_dir().join(format!("tervy-m4-migration-{}.db", std::process::id()));
        let old = Connection::open(&path).unwrap();
        old.execute_batch("CREATE TABLE session_ledger(sid INTEGER PRIMARY KEY,leader_started_at INTEGER NOT NULL,launch_id TEXT NOT NULL,owner TEXT NOT NULL); INSERT INTO session_ledger VALUES(123,456,'1','old'); PRAGMA user_version=1;").unwrap();
        drop(old);
        let store = Store::open(&path).unwrap();
        let owner: String = store
            .connection
            .query_row("SELECT owner FROM session_ledger", [], |row| row.get(0))
            .unwrap();
        assert_eq!(owner, "old");
        let record = crate::agent::Record {
            id: uuid::Uuid::new_v4().to_string(),
            project: "p".into(),
            name: "Agent".into(),
            cwd: PathBuf::from("/tmp/record-cwd"),
            role: crate::agent::Role::Side,
            launch_args: vec![],
            provider: crate::agent::Provider::Claude,
            parent: None,
            snapshot_at: None,
            session_id: Some(uuid::Uuid::new_v4().to_string()),
        };
        store.save_agent(&record).unwrap();
        let layout = crate::layout::Layout {
            active_project: Some("p".into()),
            tabs: vec![crate::layout::Tab {
                key: "agent".into(),
                project: "p".into(),
                name: "Agent".into(),
                kind: crate::layout::Kind::Agent(record.id.clone()),
                cwd: None,
                open: true,
            }],
            ..Default::default()
        };
        store.save_layout(&layout).unwrap();
        drop(store);
        let reopened = Store::open(&path).unwrap();
        let saved = reopened.agents().unwrap().remove(0);
        assert_eq!(saved.cwd, record.cwd);
        assert_eq!(saved.role, crate::agent::Role::Side);
        assert_eq!(saved.session_id, record.session_id);
        assert_eq!(reopened.layout().unwrap().unwrap(), layout);
        drop(reopened);
        std::fs::remove_file(path).unwrap();
    }
    use std::path::PathBuf;
}
