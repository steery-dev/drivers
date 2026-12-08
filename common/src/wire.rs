//! Shared wire bounds and sanitizers for driver session reports.
//!
//! Every driver emits [`harness::Listed`] and [`harness::Located`] at its boundary; calling
//! [`sanitize_listed`] and [`sanitize_located`] enforces Steery's wire contract in one place
//! so no harness can emit unbounded or control-character strings, root-pointing `lead`s, or
//! duplicate ids that would fail server validation.

use std::collections::HashSet;

use steery_sdk::wire::harness::{Listed, Located, Session};

/// Longest sub-agent `task` the server accepts (`steery_types::line::SUB_AGENT_TASK`).
pub const SUB_AGENT_TASK: usize = 200;

/// Longest sub-agent `external_id` or `lead` the server accepts (`steery_types::line::SUB_AGENT_ID`).
pub const SUB_AGENT_ID: usize = 200;

/// Longest session title or sub-agent `name` (`steery_types::line::SESSION`).
pub const SESSION_LINE: usize = 120;

/// Longest error line (`steery_types::line::TURN_ERROR`).
pub const TURN_ERROR: usize = 600;

/// Whether `raw` is a valid non-empty single-line identifier within `max` characters.
pub fn is_valid_id(raw: &str, max: usize) -> bool {
    !raw.is_empty() && raw.chars().count() <= max && !raw.chars().any(char::is_control)
}

/// Strip control characters, collapse whitespace to single spaces, and bound to `max`
/// Unicode scalar values (ending with `…` when cut). Returns `None` when empty.
pub fn bound_line(raw: &str, max: usize) -> Option<String> {
    if max == 0 {
        return None;
    }
    let mut clean = String::with_capacity(raw.len().min(max * 4));
    let mut in_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !clean.is_empty() {
                in_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if in_space {
            clean.push(' ');
            in_space = false;
        }
        clean.push(ch);
    }
    if clean.is_empty() {
        return None;
    }
    if clean.chars().count() <= max {
        return Some(clean);
    }
    let mut out: String = clean.chars().take(max.saturating_sub(1)).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('…');
    Some(out)
}

/// First non-empty line of `raw`, sanitized and bounded to `max` characters.
pub fn first_line(raw: &str, max: usize) -> Option<String> {
    raw.lines().find_map(|line| bound_line(line, max))
}

/// Normalize one session and its sub-agents to match Steery's wire contract.
pub fn sanitize_session(session: &mut Session) {
    session.title = session
        .title
        .as_deref()
        .and_then(|title| first_line(title, SESSION_LINE));

    let root_id = session.external_id.clone();
    let mut seen = HashSet::with_capacity(session.sub_agents.len());
    let mut clean = Vec::with_capacity(session.sub_agents.len());
    for mut agent in std::mem::take(&mut session.sub_agents) {
        if !is_valid_id(&agent.external_id, SUB_AGENT_ID) {
            continue;
        }
        if !seen.insert(agent.external_id.clone()) {
            continue;
        }
        agent.lead = agent
            .lead
            .filter(|lead| lead != &root_id && is_valid_id(lead, SUB_AGENT_ID));
        agent.name = agent
            .name
            .as_deref()
            .and_then(|name| bound_line(name, SESSION_LINE));
        agent.task = agent
            .task
            .as_deref()
            .and_then(|task| first_line(task, SUB_AGENT_TASK));
        clean.push(agent);
    }
    session.sub_agents = clean;
}

/// Normalize a `sessions/list` answer at the driver boundary.
pub fn sanitize_listed(mut listed: Listed) -> Listed {
    for session in &mut listed.sessions {
        sanitize_session(session);
    }
    let mut seen = HashSet::with_capacity(listed.excluded.len());
    listed
        .excluded
        .retain(|id| is_valid_id(id, SUB_AGENT_ID) && seen.insert(id.clone()));
    listed
}

/// Normalize a `sessions/locate` answer at the driver boundary.
pub fn sanitize_located(mut located: Located) -> Located {
    sanitize_session(&mut located.session);
    located
}

#[cfg(test)]
mod tests {
    use super::*;
    use steery_sdk::wire::harness::SubAgent;

    fn sub(id: &str, lead: Option<&str>, name: Option<&str>, task: Option<&str>) -> SubAgent {
        SubAgent {
            external_id: id.into(),
            lead: lead.map(str::to_owned),
            name: name.map(str::to_owned),
            task: task.map(str::to_owned),
            started_at: None,
            started_by: None,
            transcripts: Vec::new(),
        }
    }

    #[test]
    fn bounds_long_tasks_and_strips_control_chars() {
        let long = format!("\n\x1b[31m{}\x00", "a".repeat(250));
        let got = first_line(&long, SUB_AGENT_TASK).unwrap();
        assert_eq!(got.chars().count(), SUB_AGENT_TASK);
        assert!(got.ends_with('…'));
        assert!(!got.chars().any(char::is_control));
    }

    #[test]
    fn sanitizes_root_leads_duplicates_and_excluded() {
        let mut listed = Listed {
            sessions: vec![Session {
                external_id: "root-1".into(),
                cwd: None,
                title: Some(format!("First line\nSecond line {}", "x".repeat(200))),
                created_at: None,
                updated_at: 1,
                transcripts: Vec::new(),
                parent: None,
                app: false,
                sub_agents: vec![
                    sub(
                        "sub-1",
                        Some("root-1"),
                        Some(&"n".repeat(150)),
                        Some(&"t".repeat(240)),
                    ),
                    sub("sub-1", None, Some("dup"), Some("dup")),
                    sub("sub-2", Some("sub-1"), Some("nested"), Some("ok")),
                    sub("bad\nid", None, None, None),
                ],
            }],
            excluded: vec!["x".into(), "x".into(), "bad\nid".into(), "y".into()],
            complete: true,
            cursor: None,
            after: None,
            gone: Vec::new(),
        };

        listed = sanitize_listed(listed);
        let session = &listed.sessions[0];
        assert_eq!(session.title.as_deref(), Some("First line"));
        assert_eq!(session.sub_agents.len(), 2);
        assert_eq!(session.sub_agents[0].lead, None);
        assert_eq!(
            session.sub_agents[0].name.as_deref().unwrap().chars().count(),
            SESSION_LINE
        );
        assert_eq!(
            session.sub_agents[0].task.as_deref().unwrap().chars().count(),
            SUB_AGENT_TASK
        );
        assert_eq!(session.sub_agents[1].lead.as_deref(), Some("sub-1"));
        assert_eq!(listed.excluded, vec!["x".to_owned(), "y".to_owned()]);
    }
}
