//! Per-project todos shared by you and your agents. The supervisor owns all
//! persistence; every edit carries the revision it was based on, so an agent
//! cannot silently overwrite a newer change. Comments append without a
//! revision, so a discussion never blocks an edit.
use serde::{Deserialize, Serialize};

pub const MAX_TITLE: usize = 160;
pub const MAX_BODY: usize = 16 * 1024;
pub const MAX_COMMENT: usize = 4 * 1024;
pub const MAX_BLOCKERS: usize = 20;
pub const MAX_COMMENTS: usize = 200;
/// A project's open plus done todos; keeps lists and cycle checks bounded.
pub const MAX_TODOS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Todo,
    InProgress,
    /// Waiting on something outside the list (a person, a decision).
    /// Waiting on other todos is expressed with `blocked_by`.
    Blocked,
    Done,
}

impl Status {
    pub const ALL: [Status; 4] = [Self::InProgress, Self::Todo, Self::Blocked, Self::Done];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::Blocked => "blocked",
            Self::Done => "done",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|status| status.as_str() == text)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Todo => "To do",
            Self::InProgress => "In progress",
            Self::Blocked => "Blocked",
            Self::Done => "Done",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: String,
    /// "You" for the user, otherwise the agent's session name.
    pub author: String,
    pub body: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Todo {
    pub id: String,
    pub project: String,
    pub title: String,
    pub body: String,
    pub status: Status,
    /// Todos in the same project that must be done first.
    pub blocked_by: Vec<String>,
    /// The subset of `blocked_by` not yet done.
    pub open_blockers: Vec<String>,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub comments: Vec<Comment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub blocked_by: Vec<String>,
    pub open_blockers: Vec<String>,
    pub comment_count: usize,
    pub revision: i64,
    pub updated_at: i64,
}

impl Summary {
    /// Ready to work on: not done, not blocked, nothing open before it.
    pub fn ready(&self) -> bool {
        matches!(self.status, Status::Todo | Status::InProgress) && self.open_blockers.is_empty()
    }
}

/// Create (no `id`) or update (with `id` and `expected_revision`). On update,
/// fields left out keep their value.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Write {
    pub id: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub status: Option<Status>,
    pub blocked_by: Option<Vec<String>>,
    pub expected_revision: Option<i64>,
}

impl Write {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(title) = &self.title {
            let title = title.trim();
            if title.is_empty() || title.len() > MAX_TITLE || title.contains(['\n', '\r', '\0']) {
                return Err("Todo title must be one line, 1–160 bytes".into());
            }
        }
        if self
            .body
            .as_ref()
            .is_some_and(|body| body.len() > MAX_BODY || body.contains('\0'))
        {
            return Err("Todo body must be at most 16 KiB and contain no NUL".into());
        }
        if let Some(blockers) = &self.blocked_by {
            if blockers.len() > MAX_BLOCKERS {
                return Err(format!("A todo can wait on at most {MAX_BLOCKERS} others"));
            }
            if blockers.iter().any(|id| uuid::Uuid::parse_str(id).is_err()) {
                return Err("blocked_by must list todo IDs".into());
            }
        }
        match (&self.id, self.expected_revision) {
            (None, None) if self.title.is_some() => Ok(()),
            (None, None) => Err("A new todo needs a title".into()),
            (Some(id), Some(revision)) if uuid::Uuid::parse_str(id).is_ok() && revision > 0 => {
                Ok(())
            }
            _ => Err("Updates require a todo ID and its current revision".into()),
        }
    }
}

pub fn validate_comment(body: &str) -> Result<(), String> {
    let body = body.trim();
    if body.is_empty() || body.len() > MAX_COMMENT || body.contains('\0') {
        return Err("Comment must be 1 byte to 4 KiB with no NUL".into());
    }
    Ok(())
}

/// Would making `id` wait on `blockers` create a cycle? `edges` maps each
/// existing todo to what it waits on.
pub fn creates_cycle(
    id: &str,
    blockers: &[String],
    edges: &std::collections::HashMap<String, Vec<String>>,
) -> bool {
    let mut stack: Vec<&str> = blockers.iter().map(String::as_str).collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(next) = stack.pop() {
        if next == id {
            return true;
        }
        if seen.insert(next) {
            stack.extend(edges.get(next).into_iter().flatten().map(String::as_str));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_validate_create_update_and_limits() {
        let id = uuid::Uuid::new_v4().to_string();
        assert!(
            Write {
                title: Some("Ship".into()),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(Write::default().validate().is_err(), "create needs a title");
        assert!(
            Write {
                id: Some(id.clone()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Write {
                id: Some(id.clone()),
                expected_revision: Some(1),
                status: Some(Status::Done),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            Write {
                title: Some("a\nb".into()),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Write {
                title: Some("x".into()),
                blocked_by: Some(vec!["nope".into()]),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(validate_comment("  ").is_err());
        assert!(validate_comment(&"x".repeat(MAX_COMMENT + 1)).is_err());
        assert_eq!(Status::parse("in_progress"), Some(Status::InProgress));
        assert_eq!(
            serde_json::to_string(&Status::InProgress).unwrap(),
            "\"in_progress\""
        );
    }

    #[test]
    fn cycles_are_found_through_chains() {
        let edges = std::collections::HashMap::from([
            ("b".to_string(), vec!["c".to_string()]),
            ("c".to_string(), vec!["a".to_string()]),
        ]);
        assert!(creates_cycle("a", &["b".into()], &edges));
        assert!(creates_cycle("a", &["a".into()], &edges));
        assert!(!creates_cycle("d", &["b".into()], &edges));
    }
}
