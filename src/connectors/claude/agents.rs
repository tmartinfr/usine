//! Claude Code sessions running on this machine, whoever started them.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// An entry of `claude agents --json`; keys Claude leaves out are empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Agent {
    pub session_id: String,
    pub pid: Option<u32>,
    pub cwd: PathBuf,
    pub name: String,
    /// `busy`, `idle` or `waiting`.
    pub status: String,
    /// What a `waiting` session needs, e.g. `permission prompt`.
    pub waiting_for: Option<String>,
    /// Unix time in milliseconds.
    pub started_at: i64,
}

/// Running sessions, oldest first. `command`: Claude Code executable.
pub fn agents(command: &str) -> Result<Vec<Agent>> {
    let output = Command::new(command)
        .args(["agents", "--json"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {command}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{command} agents failed: {}", stderr.trim());
    }
    parse(&output.stdout)
}

fn parse(json: &[u8]) -> Result<Vec<Agent>> {
    let mut agents: Vec<Agent> =
        serde_json::from_slice(json).context("unexpected output of claude agents --json")?;
    agents.sort_by_key(|a| a.started_at);
    Ok(agents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sessions_oldest_first() {
        let agents = parse(
            br#"[
                {"pid":2,"cwd":"/w/api","kind":"interactive","startedAt":2000,"sessionId":"b",
                 "name":"Fix retries","status":"waiting","waitingFor":"permission prompt"},
                {"cwd":"/w/web","startedAt":1000,"sessionId":"a"}
            ]"#,
        )
        .unwrap();
        assert_eq!(agents[0].session_id, "a");
        assert_eq!(agents[0].pid, None);
        assert_eq!(
            agents[1],
            Agent {
                session_id: "b".into(),
                pid: Some(2),
                cwd: "/w/api".into(),
                name: "Fix retries".into(),
                status: "waiting".into(),
                waiting_for: Some("permission prompt".into()),
                started_at: 2000,
            }
        );
        assert!(parse(b"Usage: claude").is_err());
        assert!(agents_error("/nonexistent/claude").contains("cannot run"));
    }

    fn agents_error(command: &str) -> String {
        agents(command).unwrap_err().to_string()
    }
}
