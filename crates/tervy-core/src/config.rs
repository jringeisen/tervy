//! Global, user-authored configuration. No repository config is read.
//! All filesystem work belongs to the supervisor thread, never a view update.
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub settings: Settings,
    pub projects: Vec<Project>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub scrollback_lines: usize,
    pub font_family: String,
    pub font_size: f32,
    pub option_as_meta: bool,
    /// system, dark, light, or warm-dark.
    pub theme: String,
    pub sidebar_width: Option<f32>,
    pub notifications: NotificationSettings,
}

/// `[settings.notifications]`. Desktop notifications for sessions you are
/// not looking at; all on by default.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationSettings {
    pub enabled: bool,
    /// Process crashed, gave up retrying, or recovered after a crash.
    pub process_failures: bool,
    /// Agent waiting for approval or otherwise needing attention.
    pub agent_attention: bool,
    /// Agent finished a turn or the turn failed.
    pub agent_finished: bool,
}
impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            process_failures: true,
            agent_attention: true,
            agent_finished: true,
        }
    }
}
impl NotificationSettings {
    pub fn allows(&self, kind: crate::notify::NoticeKind) -> bool {
        use crate::notify::NoticeKind;
        self.enabled
            && match kind {
                NoticeKind::ProcessFailed { .. }
                | NoticeKind::ProcessGaveUp
                | NoticeKind::ProcessRecovered => self.process_failures,
                NoticeKind::AgentNeedsAttention => self.agent_attention,
                NoticeKind::AgentFinished | NoticeKind::AgentTurnFailed => self.agent_finished,
            }
    }
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            scrollback_lines: 5000,
            font_family: "Menlo".into(),
            font_size: 14.,
            option_as_meta: false,
            theme: "system".into(),
            sidebar_width: None,
            notifications: NotificationSettings::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub processes: Vec<ProcessSpec>,
    #[serde(default)]
    pub terminals: Vec<TerminalSpec>,
    #[serde(default)]
    pub agents: AgentDefaults,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessSpec {
    pub id: String,
    pub name: String,
    pub command: String,
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub restart: RestartPolicy,
    #[serde(default = "default_signal")]
    pub stop_signal: String,
    #[serde(default = "default_timeout")]
    pub stop_timeout_secs: u64,
    pub shell: Option<String>,
}
fn default_signal() -> String {
    "SIGINT".into()
}
fn default_timeout() -> u64 {
    10
}
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestartPolicy {
    pub policy: String,
    pub max_retries: u32,
}
impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            policy: "never".into(),
            max_retries: 5,
        }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSpec {
    pub name: String,
    pub cwd: Option<PathBuf>,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentDefaults {
    pub default_provider: Option<String>,
}

pub fn support_directory() -> PathBuf {
    std::env::var_os("TERVY_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join("Library/Application Support/Tervy")
        })
}

/// Move state from the pre-rename application directory on the first launch.
/// An explicit TERVY_HOME is an isolated state directory and is never migrated.
pub fn migrate_legacy_state() -> Result<(), String> {
    if std::env::var_os("TERVY_HOME").is_some() {
        return Ok(());
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let parent = home.join("Library/Application Support");
    migrate_legacy_state_at(&parent)
}

fn migrate_legacy_state_at(parent: &Path) -> Result<(), String> {
    let legacy = parent.join("DevDesk");
    let current = parent.join("Tervy");
    if current.exists() || !legacy.exists() {
        return Ok(());
    }
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(legacy.join("devdesk.lock"))
        .map_err(|error| format!("Cannot lock previous Tervy state: {error}"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("Quit the previous Tervy build before migrating its data".into());
    }
    std::fs::rename(&legacy, &current)
        .map_err(|error| format!("Cannot move previous Tervy state: {error}"))?;
    if let Err(error) = relocate_legacy_meeting_paths(&current, &legacy) {
        let rollback = std::fs::rename(&current, &legacy);
        return Err(format!(
            "Cannot migrate previous Tervy meetings: {error}; rollback: {rollback:?}"
        ));
    }
    let _ = std::fs::rename(current.join("devdesk.lock"), current.join("tervy.lock"));
    Ok(())
}

fn relocate_legacy_meeting_paths(current: &Path, legacy: &Path) -> Result<(), String> {
    let database = current.join("state.db");
    if !database.exists() {
        return Ok(());
    }
    let mut connection =
        rusqlite::Connection::open(&database).map_err(|error| error.to_string())?;
    let has_meetings: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='meetings'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if has_meetings == 0 {
        return Ok(());
    }
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let records: Vec<(String, String)> = {
        let mut query = transaction
            .prepare("SELECT id, record FROM meetings")
            .map_err(|error| error.to_string())?;
        query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|error| error.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|error| error.to_string())?
    };
    for (id, raw) in records {
        let mut record: serde_json::Value =
            serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        let mut changed = false;
        for key in ["audio_path", "microphone_path"] {
            if let Some(path) = record.get(key).and_then(serde_json::Value::as_str)
                && let Ok(relative) = Path::new(path).strip_prefix(legacy)
            {
                record[key] = serde_json::Value::String(
                    current.join(relative).to_string_lossy().into_owned(),
                );
                changed = true;
            }
        }
        if changed {
            transaction
                .execute(
                    "UPDATE meetings SET record=?1 WHERE id=?2",
                    (record.to_string(), id),
                )
                .map_err(|error| error.to_string())?;
        }
    }
    transaction.commit().map_err(|error| error.to_string())
}

pub fn parse(text: &str, home: &Path) -> Result<Config, String> {
    if text.len() > 1_000_000 {
        return Err("config.toml exceeds 1 MB".into());
    }
    let mut config: Config =
        toml::from_str(text).map_err(|error| format!("config.toml: {error}"))?;
    if config.settings.scrollback_lines > 100_000 {
        return Err("settings.scrollback_lines must be between 0 and 100000".into());
    }
    if !(8. ..=32.).contains(&config.settings.font_size)
        || config.settings.font_family.trim().is_empty()
    {
        return Err("font_size must be 8–32 and font_family must not be empty".into());
    }
    if !["system", "dark", "light", "warm-dark"].contains(&config.settings.theme.as_str()) {
        return Err("settings.theme must be system, dark, light, or warm-dark".into());
    }
    if config
        .settings
        .sidebar_width
        .is_some_and(|width| !(220. ..=520.).contains(&width))
    {
        return Err("settings.sidebar_width must be 220–520".into());
    }
    let mut ids = HashSet::new();
    for project in &mut config.projects {
        if !slug(&project.id) || !ids.insert(project.id.clone()) {
            return Err(format!(
                "Project ID '{}' must be unique and use letters, digits, '-' or '_'",
                project.id
            ));
        }
        if project.name.trim().is_empty() {
            return Err(format!("Project '{}' needs a name", project.id));
        }
        project.path = expand(&project.path, home);
        if !project.path.is_absolute() || !project.path.is_dir() {
            return Err(format!(
                "Project '{}': folder does not exist: {}",
                project.name,
                project.path.display()
            ));
        }
        let mut processes = HashSet::new();
        for process in &project.processes {
            if !slug(&process.id) || !processes.insert(&process.id) {
                return Err(format!(
                    "Project '{}': process ID '{}' is invalid or duplicated",
                    project.name, process.id
                ));
            }
            if process.command.trim().is_empty() || process.name.trim().is_empty() {
                return Err(format!(
                    "Process '{}': name and command are required",
                    process.id
                ));
            }
            if !["SIGINT", "SIGTERM", "SIGHUP"].contains(&process.stop_signal.as_str())
                || !(1..=300).contains(&process.stop_timeout_secs)
            {
                return Err(format!(
                    "Process '{}': invalid stop signal or timeout (1–300 seconds)",
                    process.id
                ));
            }
            if !["never", "on-failure"].contains(&process.restart.policy.as_str())
                || process.restart.max_retries > 100
            {
                return Err(format!("Process '{}': invalid restart policy", process.id));
            }
            if process
                .shell
                .as_deref()
                .is_some_and(|shell| shell != "interactive")
            {
                return Err(format!(
                    "Process '{}': shell may only be 'interactive'",
                    process.id
                ));
            }
            for key in process.env.keys() {
                if key.is_empty() || key.contains(['=', '\0']) {
                    return Err(format!("Process '{}': invalid environment key", process.id));
                }
            }
        }
        let mut terminal_names = HashSet::new();
        for terminal in &mut project.terminals {
            if terminal.name.trim().is_empty() || !terminal_names.insert(terminal.name.clone()) {
                return Err(format!(
                    "Project '{}': terminal preset names must be nonempty and unique",
                    project.name
                ));
            }
            if let Some(cwd) = &terminal.cwd {
                let expanded = expand(cwd, home);
                let expanded = if expanded.is_absolute() {
                    expanded
                } else {
                    project.path.join(expanded)
                };
                if !expanded.is_dir() {
                    return Err(format!(
                        "Terminal preset '{}': folder does not exist",
                        terminal.name
                    ));
                }
                terminal.cwd = Some(expanded);
            }
        }
        if project
            .agents
            .default_provider
            .as_deref()
            .is_some_and(|provider| crate::agent::Provider::from_command(provider).is_none())
        {
            return Err(format!(
                "Project '{}': unknown agent provider",
                project.name
            ));
        }
    }
    Ok(config)
}
fn slug(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_')
}
fn expand(path: &Path, home: &Path) -> PathBuf {
    if path == Path::new("~") {
        home.into()
    } else if let Ok(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else {
        path.into()
    }
}

pub fn read(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    parse(
        &text,
        &PathBuf::from(std::env::var_os("HOME").unwrap_or_default()),
    )
}

pub fn initialize(path: &Path) -> Result<(), String> {
    let parent = path.parent().ok_or("config path has no parent")?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Ok(mut file) => file.write_all(b"# Tervy global configuration. Projects are added with Add Project.\n[settings]\nscrollback_lines = 5000\nfont_family = \"Menlo\"\nfont_size = 14\n").map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Read again at mutation time: never overwrite an invalid hand edit with
/// the actor's last-good mirror. toml_edit preserves existing comments.
pub fn append_project(path: &Path, folder: &Path) -> Result<(Config, String), String> {
    let current = read(path)?;
    let folder = std::fs::canonicalize(folder).map_err(|error| error.to_string())?;
    if !folder.is_dir() {
        return Err("Choose a folder".into());
    }
    if let Some(existing) = current
        .projects
        .iter()
        .find(|project| std::fs::canonicalize(&project.path).ok().as_ref() == Some(&folder))
    {
        return Ok((current.clone(), existing.id.clone()));
    }
    let name = folder
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let base: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = base.trim_matches('-');
    let base = if base.is_empty() { "project" } else { base };
    let mut id = base.chars().take(90).collect::<String>();
    let mut suffix = 2;
    while current.projects.iter().any(|project| project.id == id) {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let mut document: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error: toml_edit::TomlError| error.to_string())?;
    if document.get("projects").is_none() {
        document["projects"] = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let projects = document["projects"]
        .as_array_of_tables_mut()
        .ok_or("projects must use [[projects]] tables")?;
    let mut project = toml_edit::Table::new();
    project["id"] = toml_edit::value(&id);
    project["name"] = toml_edit::value(name);
    project["path"] = toml_edit::value(folder.to_string_lossy().as_ref());
    projects.push(project);
    let output = document.to_string();
    let config = parse(
        &output,
        &PathBuf::from(std::env::var_os("HOME").unwrap_or_default()),
    )?;
    let temporary = path.with_file_name(format!(".config-{}.tmp", std::process::id()));
    let mut created = false;
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        created = true;
        file.write_all(output.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| error.to_string())?;
        // Catch hand edits made before this check. This is best-effort, not an
        // atomic compare-and-swap with external editors.
        if std::fs::read_to_string(path).map_err(|error| error.to_string())? != text {
            return Err("config.toml changed while adding the project; try again".into());
        }
        std::fs::rename(&temporary, path).map_err(|error| error.to_string())
    })();
    if created && result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result?;
    Ok((config, id))
}

/// Append a stopped process to a fresh on-disk snapshot, preserving comments.
pub fn append_process(
    path: &Path,
    project: &str,
    name: &str,
    command: &str,
) -> Result<Config, String> {
    let name = name.trim();
    let command = command.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err("Enter a process name (1–100 characters)".into());
    }
    if command.is_empty() || command.len() > 8192 || command.contains('\0') {
        return Err("Enter a command (up to 8 KiB)".into());
    }
    let original = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let current = parse(&original, &home)?;
    let configured = current
        .projects
        .iter()
        .find(|item| item.id == project)
        .ok_or("Project is no longer configured")?;
    let base: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = base.trim_matches('-');
    let base: String = if base.is_empty() { "process" } else { base }
        .chars()
        .take(80)
        .collect();
    let mut id = base.clone();
    let mut suffix = 2;
    while configured.processes.iter().any(|process| process.id == id) {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|error: toml_edit::TomlError| error.to_string())?;
    let table = document
        .get_mut("projects")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .and_then(|projects| {
            projects
                .iter_mut()
                .find(|item| item.get("id").and_then(toml_edit::Item::as_str) == Some(project))
        })
        .ok_or("projects must use [[projects]] tables")?;
    if table.get("processes").is_none() {
        table["processes"] = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let processes = table["processes"]
        .as_array_of_tables_mut()
        .ok_or("processes must use [[projects.processes]] tables")?;
    let mut process = toml_edit::Table::new();
    process["id"] = toml_edit::value(id);
    process["name"] = toml_edit::value(name);
    process["command"] = toml_edit::value(command);
    process["autostart"] = toml_edit::value(false);
    processes.push(process);
    let output = document.to_string();
    let config = parse(&output, &home)?;
    let temporary = path.with_file_name(format!(".add-process-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        file.write_all(output.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| error.to_string())?;
        // Best-effort editor race check, matching the other config mutations.
        if std::fs::read_to_string(path).map_err(|error| error.to_string())? != original {
            return Err("config.toml changed while adding the process; try again".into());
        }
        std::fs::rename(&temporary, path).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result?;
    Ok(config)
}

/// Edit a process definition without changing its stable ID or other advanced fields.
/// Running processes keep their existing command until explicitly restarted.
pub fn edit_process(
    path: &Path,
    project_id: &str,
    process_id: &str,
    name: &str,
    command: &str,
    autostart: bool,
) -> Result<Config, String> {
    let name = name.trim();
    let command = command.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err("Enter a process name (1–100 characters)".into());
    }
    if command.is_empty() || command.len() > 8192 || command.contains('\0') {
        return Err("Enter a command (up to 8 KiB)".into());
    }
    let original = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|error: toml_edit::TomlError| error.to_string())?;
    let process = document
        .get_mut("projects")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .and_then(|projects| {
            projects.iter_mut().find(|project| {
                project.get("id").and_then(toml_edit::Item::as_str) == Some(project_id)
            })
        })
        .and_then(|project| project.get_mut("processes"))
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .and_then(|processes| {
            processes.iter_mut().find(|process| {
                process.get("id").and_then(toml_edit::Item::as_str) == Some(process_id)
            })
        })
        .ok_or("Process is no longer configured")?;
    process["name"] = toml_edit::value(name);
    process["command"] = toml_edit::value(command);
    process["autostart"] = toml_edit::value(autostart);
    let output = document.to_string();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let config = parse(&output, &home)?;
    let temporary = path.with_file_name(format!(".edit-process-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        file.write_all(output.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| error.to_string())?;
        if std::fs::read_to_string(path).map_err(|error| error.to_string())? != original {
            return Err("config.toml changed while editing the process; try again".into());
        }
        std::fs::rename(&temporary, path).map_err(|error| error.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result?;
    Ok(config)
}

/// Remove only a Tervy configuration entry; project files are never touched.
/// Re-read before atomic replacement to preserve comments and reject editor races.
pub fn remove(path: &Path, project_id: &str, process_id: Option<&str>) -> Result<Config, String> {
    let original = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    let projects = document
        .get_mut("projects")
        .and_then(|item| item.as_array_of_tables_mut())
        .ok_or("projects must use [[projects]] tables")?;
    let index = projects
        .iter()
        .position(|table| table.get("id").and_then(|item| item.as_str()) == Some(project_id))
        .ok_or("Project is no longer configured")?;
    if let Some(process_id) = process_id {
        let processes = projects
            .get_mut(index)
            .unwrap()
            .get_mut("processes")
            .and_then(|item| item.as_array_of_tables_mut())
            .ok_or("Process is no longer configured")?;
        let index = processes
            .iter()
            .position(|table| table.get("id").and_then(|item| item.as_str()) == Some(process_id))
            .ok_or("Process is no longer configured")?;
        processes.remove(index);
    } else {
        projects.remove(index);
    }
    let output = document.to_string();
    let config = parse(
        &output,
        &PathBuf::from(std::env::var_os("HOME").unwrap_or_default()),
    )?;
    let temporary = path.with_file_name(format!(".remove-{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|e| e.to_string())?;
    let result = (|| {
        file.write_all(output.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        if std::fs::read_to_string(path).map_err(|e| e.to_string())? != original {
            return Err("config.toml changed while removing the entry; try again".into());
        }
        std::fs::rename(&temporary, path).map_err(|e| e.to_string())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notification_settings_default_on_and_parse_per_kind() {
        use crate::notify::NoticeKind;
        let home = std::env::temp_dir();
        let config = parse("", &home).unwrap();
        assert_eq!(
            config.settings.notifications,
            NotificationSettings::default()
        );
        assert!(
            config
                .settings
                .notifications
                .allows(NoticeKind::AgentFinished)
        );
        let config = parse("[settings.notifications]\nagent_finished = false\n", &home).unwrap();
        let settings = &config.settings.notifications;
        assert!(!settings.allows(NoticeKind::AgentFinished));
        assert!(!settings.allows(NoticeKind::AgentTurnFailed));
        assert!(settings.allows(NoticeKind::ProcessGaveUp));
        let off = parse("[settings.notifications]\nenabled = false\n", &home).unwrap();
        assert!(
            !off.settings
                .notifications
                .allows(NoticeKind::AgentNeedsAttention)
        );
        assert!(parse("[settings.notifications]\nbogus = true\n", &home).is_err());
    }
    #[test]
    fn migrates_previous_state_and_meeting_audio_paths() {
        let parent = std::env::temp_dir().join(format!("tervy-migration-{}", uuid::Uuid::new_v4()));
        let legacy = parent.join("DevDesk");
        let current = parent.join("Tervy");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("config.toml"), "[settings]\nfont_size = 16\n").unwrap();
        let old_audio = legacy.join("meetings/audio.wav");
        std::fs::create_dir_all(old_audio.parent().unwrap()).unwrap();
        std::fs::write(&old_audio, b"audio").unwrap();
        let database = rusqlite::Connection::open(legacy.join("state.db")).unwrap();
        database
            .execute(
                "CREATE TABLE meetings (id TEXT PRIMARY KEY, record TEXT)",
                [],
            )
            .unwrap();
        database
            .execute(
                "INSERT INTO meetings VALUES (?1, ?2)",
                (
                    "meeting-1",
                    serde_json::json!({"audio_path": old_audio, "notes": "kept"}).to_string(),
                ),
            )
            .unwrap();
        drop(database);

        migrate_legacy_state_at(&parent).unwrap();
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read(current.join("config.toml")).unwrap(),
            b"[settings]\nfont_size = 16\n"
        );
        assert_eq!(
            std::fs::read(current.join("meetings/audio.wav")).unwrap(),
            b"audio"
        );
        assert!(current.join("tervy.lock").exists());
        let database = rusqlite::Connection::open(current.join("state.db")).unwrap();
        let raw: String = database
            .query_row("SELECT record FROM meetings", [], |row| row.get(0))
            .unwrap();
        let record: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            record["audio_path"],
            current
                .join("meetings/audio.wav")
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(record["notes"], "kept");
        migrate_legacy_state_at(&parent).unwrap();
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn editing_process_preserves_identity_comments_and_advanced_settings() {
        let directory =
            std::env::temp_dir().join(format!("tervy-edit-process-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.toml");
        std::fs::write(&path, format!(
            "# user's comment\n[[projects]]\nid = 'app'\nname = 'App'\npath = '{}'\n[[projects.processes]]\nid = 'server'\nname = 'Server'\ncommand = 'old command'\nautostart = false\nstop_timeout_secs = 20\n",
            directory.display()
        )).unwrap();
        let config =
            edit_process(&path, "app", "server", "New server", "new command", true).unwrap();
        let process = &config.projects[0].processes[0];
        assert_eq!(process.id, "server");
        assert_eq!(process.name, "New server");
        assert_eq!(process.command, "new command");
        assert!(process.autostart);
        assert_eq!(process.stop_timeout_secs, 20);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# user's comment")
        );
        assert!(edit_process(&path, "app", "missing", "No", "command", false).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn validates_duplicates_and_preserves_project_comments() {
        let directory = std::env::temp_dir().join(format!("tervy-config-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.toml");
        std::fs::write(
            &path,
            "# keep my comment\n[settings]\nscrollback_lines = 321\n",
        )
        .unwrap();
        let (config, id) = append_project(&path, &directory).unwrap();
        assert_eq!(config.settings.scrollback_lines, 321);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# keep my comment")
        );
        assert_eq!(append_project(&path, &directory).unwrap().1, id);
        let duplicate = format!(
            "[[projects]]\nid='a'\nname='A'\npath='{}'\n",
            directory.display()
        );
        assert!(
            parse(&duplicate.repeat(2), &directory)
                .unwrap_err()
                .contains("unique")
        );
        assert!(parse("[settings]\nscrollback_lines=100001", &directory).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
