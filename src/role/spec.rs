//! Role specification: name, description, allowed tools, permission mode,
//! prompt template, agent CLI, model. See `docs/design.md` §6.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::a2a::model::AgentSkill;

/// Which agent CLI runs in the panel for a given role (`docs/design.md` §0 #9).
/// Serialised lowercase so `roles.toml` reads `agent_cli = "claude"`; the
/// `clap::ValueEnum` derive renders the same lowercase spellings for the
/// `caucus --agent-cli <claude|codex>` launch flag.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum AgentCli {
    /// `claude` (Claude Code). Default when `agent_cli` is omitted.
    #[default]
    Claude,
    /// `codex` (OpenAI Codex CLI). Useful as an adversarial second opinion.
    Codex,
}

impl AgentCli {
    /// Binary name to invoke. Every binary is expected on `PATH`.
    pub fn binary(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

/// How a panel of a role talks to caucus (`docs/design.md` §13.7): from its
/// shell (`caucus task update`, `caucus signal note`), or through one MCP tool
/// it was given when it has no shell. `roles.toml` spells it
/// `reports_via = "shell"` (the default) or `reports_via = "tool:<name>"`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ReportsVia {
    #[default]
    Shell,
    /// The MCP tool that reports a task, named as the agent sees it.
    Tool(String),
}

impl std::str::FromStr for ReportsVia {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.strip_prefix("tool:") {
            None if s == "shell" => Ok(Self::Shell),
            Some(name) if !name.is_empty() && !name.contains(char::is_whitespace) => {
                Ok(Self::Tool(name.to_string()))
            }
            _ => Err(format!(
                "reports_via must be \"shell\" or \"tool:<name>\"; got \"{s}\""
            )),
        }
    }
}

impl TryFrom<String> for ReportsVia {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<ReportsVia> for String {
    fn from(r: ReportsVia) -> Self {
        match r {
            ReportsVia::Shell => "shell".to_string(),
            ReportsVia::Tool(name) => format!("tool:{name}"),
        }
    }
}

/// Static specification for a role (`docs/design.md` §6 / §9).
///
/// `permission_mode` is kept as a free-form `String` matching the exact
/// `--permission-mode` value the backend CLI accepts (e.g. `default`,
/// `acceptEdits`, `plan`, `bypassPermissions`), so a `roles.toml` value can be
/// copy-pasted straight from the CLI's help text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleSpec {
    pub name: String,
    pub description: String,
    /// Tools that run without a permission prompt (`claude --allowedTools`).
    /// Every panel skips prompts anyway, so this restricts nothing; `tools`
    /// does. `Task` MUST NOT appear here (`docs/design.md` §0 #13, Invariant
    /// I-7) — `caucus doctor` warns if it does.
    pub allowed_tools: Vec<String>,
    /// `--permission-mode` value passed to the backend CLI verbatim.
    pub permission_mode: String,
    /// Path (relative to the caucus install / repo root) of the system-prompt
    /// markdown file for this role. Resolved at spawn time.
    pub system_prompt_template: String,
    /// Which agent CLI to spawn for this role. Defaults to Claude.
    #[serde(default)]
    pub agent_cli: AgentCli,
    /// Optional model override. `None` means the CLI's own default tier.
    #[serde(default)]
    pub model: Option<String>,
    /// The built-in tools the agent has at all (`claude --tools`); empty is
    /// none. `None` passes no flag, leaving the CLI's default set.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// An MCP config file for the agent (`claude --mcp-config`), relative to
    /// the repo root unless absolute.
    #[serde(default)]
    pub mcp_config: Option<PathBuf>,
    /// Load MCP servers only from `--mcp-config` (`claude
    /// --strict-mcp-config`), ignoring user and project MCP config.
    #[serde(default)]
    pub strict_mcp_config: bool,
    /// What a panel of this role offers, for its A2A agent card
    /// (`docs/design.md` §13.5); empty gives one skill named after the role.
    #[serde(default)]
    pub skills: Vec<AgentSkill>,
    /// How the agent reports tasks and notes; decides the contracts appended
    /// to its prompt and the reminder text.
    #[serde(default)]
    pub reports_via: ReportsVia,
}

impl RoleSpec {
    /// Render `allowed_tools` as the comma-separated string the CLIs accept.
    pub fn allowed_tools_csv(&self) -> String {
        self.allowed_tools.join(",")
    }

    /// Whether this role's `allowed_tools` or `tools` contains the forbidden
    /// `Task` tool (Invariant I-7). `caucus doctor` surfaces this.
    pub fn allows_task(&self) -> bool {
        self.allowed_tools
            .iter()
            .chain(self.tools.iter().flatten())
            .any(|t| t == "Task")
    }

    /// Drop `Task` from `allowed_tools` and `tools` (Invariant I-7).
    pub fn strip_task(&mut self) {
        self.allowed_tools.retain(|t| t != "Task");
        if let Some(tools) = &mut self.tools {
            tools.retain(|t| t != "Task");
        }
    }

    /// Whether an agent in this role can make the task reports its contract
    /// asks for: a shell role runs `caucus task update`, which a `tools` list
    /// without Bash takes away.
    pub fn can_report_tasks(&self) -> bool {
        match &self.reports_via {
            ReportsVia::Shell => self
                .tools
                .as_ref()
                .is_none_or(|tools| tools.iter().any(|t| t == "Bash" || t.starts_with("Bash("))),
            ReportsVia::Tool(_) => true,
        }
    }

    /// Whether this role restricts the agent's tools — what only the claude
    /// backend can enforce.
    pub fn restricts_tools(&self) -> bool {
        self.tools.is_some() || self.mcp_config.is_some() || self.strict_mcp_config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str, tools: &[&str]) -> RoleSpec {
        RoleSpec {
            name: name.into(),
            description: format!("test role {name}"),
            allowed_tools: tools.iter().map(|t| (*t).to_string()).collect(),
            permission_mode: "default".into(),
            system_prompt_template: format!("roles/{name}.md"),
            agent_cli: AgentCli::Claude,
            model: None,
            tools: None,
            mcp_config: None,
            strict_mcp_config: false,
            skills: Vec::new(),
            reports_via: Default::default(),
        }
    }

    #[test]
    fn csv_preserves_order() {
        let s = sample("reviewer", &["Read", "Glob", "Grep"]);
        assert_eq!(s.allowed_tools_csv(), "Read,Glob,Grep");
    }

    #[test]
    fn detects_forbidden_task_tool() {
        assert!(sample("x", &["Read", "Task"]).allows_task());
        assert!(!sample("x", &["Read", "Grep"]).allows_task());
        let mut restricted = sample("x", &["Read"]);
        restricted.tools = Some(vec!["Read".into(), "Task".into()]);
        assert!(restricted.allows_task());
        restricted.strip_task();
        assert!(!restricted.allows_task());
        assert_eq!(restricted.tools, Some(vec!["Read".to_string()]));
    }

    #[test]
    fn agent_cli_serde_is_lowercase() {
        assert_eq!(
            serde_json::to_string(&AgentCli::Codex).unwrap(),
            "\"codex\""
        );
    }
}
