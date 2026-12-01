//! Reusable prompts with `{{placeholders}}`, for all projects or one. You
//! insert them into a terminal or agent from Cmd-P; agents can list and read
//! them through Tervy MCP. The supervisor owns persistence and revisions.
use serde::{Deserialize, Serialize};

pub const MAX_NAME: usize = 80;
pub const MAX_BODY: usize = 8 * 1024;
pub const MAX_TEMPLATES: usize = 200;
pub const MAX_PLACEHOLDER: usize = 40;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    pub id: String,
    /// None: available in every project.
    pub project: Option<String>,
    pub name: String,
    pub body: String,
    pub revision: i64,
    pub updated_at: i64,
}

impl Template {
    pub fn placeholders(&self) -> Vec<String> {
        placeholders(&self.body)
    }

    /// Visible from `project`: global templates and that project's own.
    pub fn visible_in(&self, project: &str) -> bool {
        self.project.as_deref().is_none_or(|own| own == project)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Write {
    pub id: Option<String>,
    pub project: Option<String>,
    pub name: String,
    pub body: String,
    pub expected_revision: Option<i64>,
}

impl Write {
    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() || name.len() > MAX_NAME || name.contains(['\n', '\r', '\0']) {
            return Err("Template name must be one line, 1–80 bytes".into());
        }
        if self.body.trim().is_empty() || self.body.len() > MAX_BODY || self.body.contains('\0') {
            return Err("Template text must be 1 byte to 8 KiB with no NUL".into());
        }
        match (&self.id, self.expected_revision) {
            (None, None) => Ok(()),
            (Some(id), Some(revision)) if uuid::Uuid::parse_str(id).is_ok() && revision > 0 => {
                Ok(())
            }
            _ => Err("Updates require a template ID and its current revision".into()),
        }
    }
}

fn placeholder_name(inner: &str) -> Option<&str> {
    let name = inner.trim();
    (!name.is_empty()
        && name.len() <= MAX_PLACEHOLDER
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '_' | '-')))
    .then_some(name)
}

/// Spans of `{{name}}` placeholders in order: (byte range, name).
fn spans(body: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(open) = body[at..].find("{{").map(|i| at + i) {
        let Some(close) = body[open + 2..].find("}}").map(|i| open + 2 + i) else {
            break;
        };
        match placeholder_name(&body[open + 2..close]) {
            Some(name) => {
                found.push((open..close + 2, name));
                at = close + 2;
            }
            // Not a placeholder (code, JSON): skip one brace and keep looking.
            None => at = open + 1,
        }
    }
    found
}

/// Distinct placeholder names, in first-use order.
pub fn placeholders(body: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (_, name) in spans(body) {
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_owned());
        }
    }
    names
}

/// Replace every placeholder with its value; names without a value stay as
/// written. Values are inserted literally (never re-expanded).
pub fn fill(body: &str, values: &[(String, String)]) -> String {
    let mut out = String::with_capacity(body.len());
    let mut last = 0;
    for (range, name) in spans(body) {
        out.push_str(&body[last..range.start]);
        match values.iter().find(|(key, _)| key == name) {
            Some((_, value)) => out.push_str(value),
            None => out.push_str(&body[range.clone()]),
        }
        last = range.end;
    }
    out.push_str(&body[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_found_once_in_order_and_code_braces_are_left_alone() {
        let body = "Review {{ file }} for {{concern}}. Check {{file}} again. JSON: {\"a\": {{\"b\": 1}}} and {{}} and {{no/slash}}";
        assert_eq!(placeholders(body), ["file", "concern"]);
        let filled = fill(
            body,
            &[
                ("file".into(), "src/main.rs".into()),
                ("concern".into(), "{{file}} races".into()),
            ],
        );
        assert_eq!(
            filled,
            "Review src/main.rs for {{file}} races. Check src/main.rs again. JSON: {\"a\": {{\"b\": 1}}} and {{}} and {{no/slash}}"
        );
        assert_eq!(fill("Hi {{name}}", &[]), "Hi {{name}}");
        assert_eq!(placeholders("unclosed {{name"), Vec::<String>::new());
    }

    #[test]
    fn writes_validate_and_scope_visibility() {
        assert!(
            Write {
                name: "Review".into(),
                body: "x".into(),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            Write {
                name: " ".into(),
                body: "x".into(),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Write {
                name: "n".into(),
                body: " ".into(),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Write {
                id: Some(uuid::Uuid::new_v4().to_string()),
                name: "n".into(),
                body: "x".into(),
                ..Default::default()
            }
            .validate()
            .is_err(),
            "update needs a revision"
        );
        let mut template = Template {
            id: "t".into(),
            project: None,
            name: "n".into(),
            body: "b".into(),
            revision: 1,
            updated_at: 0,
        };
        assert!(template.visible_in("p"));
        template.project = Some("q".into());
        assert!(!template.visible_in("p") && template.visible_in("q"));
    }
}
