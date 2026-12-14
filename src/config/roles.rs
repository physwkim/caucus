//! Parse `roles.toml` (`docs/design.md` §6):
//!
//! ```toml
//! [roles.architect]
//! description = "..."
//! allowed_tools = ["Read", "Glob", "Grep", "TodoWrite"]
//! permission_mode = "plan"
//! system_prompt_template = "roles/architect.md"
//! agent_cli = "claude"
//! model = "opus"
//! ```
//!
//! A top-level `main = "<role>"` names the main worker panel's role (default
//! `main`). A top-level `closed = ["main", ...]` makes those roles the whole
//! role set (`RoleRegistry::configured`): nothing else spawns, and a spawn may
//! not change them. Absent, roles are open — any label spawns as an ad-hoc
//! role.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::warn;

use crate::a2a::model::AgentSkill;
use crate::role::spec::{AgentCli, ReportsVia, RoleSpec};

/// On-disk representation of a `roles.toml` file. One entry per role.
///
/// `deny_unknown_fields` so a misplaced top-level table (e.g. `[architect]`
/// instead of `[roles.architect]`, or a `[settings]` block in the wrong file)
/// is a hard parse error the user sees, not silently dropped.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RolesConfig {
    pub roles: BTreeMap<String, RoleEntry>,
    /// The main worker panel's role, if this layer names one.
    pub main: Option<String>,
    /// The closed role set, if this layer declares one.
    pub closed: Option<Vec<String>>,
}

/// One `[roles.<name>]` table.
///
/// `deny_unknown_fields` so a typo'd key (`permision_mode`, `allowed_tool`,
/// `cli`) fails the parse rather than being silently ignored — leaving the role
/// quietly running on defaults the user thought they had overridden.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleEntry {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default = "default_permission_mode")]
    pub permission_mode: String,
    pub system_prompt_template: String,
    #[serde(default)]
    pub agent_cli: AgentCli,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub mcp_config: Option<PathBuf>,
    #[serde(default)]
    pub strict_mcp_config: bool,
    /// `[[roles.<name>.skills]]`: the role's A2A agent-card skills.
    #[serde(default)]
    pub skills: Vec<AgentSkill>,
    /// `reports_via = "shell" | "tool:<name>"`.
    #[serde(default)]
    pub reports_via: ReportsVia,
}

fn default_permission_mode() -> String {
    "default".to_string()
}

/// Drop the `Task` tool from a role's allowlist (Invariant I-7), warning once
/// per offending role. Returns the filtered list.
fn strip_task(role: &str, tools: Vec<String>) -> Vec<String> {
    if tools.iter().any(|t| t == "Task") {
        warn!(
            role,
            "stripping forbidden `Task` tool from role allowlist — nested \
             in-session sub-agents are invisible to caucus (design.md §0 #13, \
             Invariant I-7)"
        );
        tools.into_iter().filter(|t| t != "Task").collect()
    } else {
        tools
    }
}

/// Errors from loading `roles.toml`.
#[derive(Debug, Error)]
pub enum RolesError {
    #[error("roles io ({path}): {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("roles toml ({path}): {source}")]
    Toml {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

impl RolesConfig {
    /// Read one `roles.toml`. A missing file yields an empty config so the
    /// global+project merge can short-circuit.
    pub fn load(path: &Path) -> Result<Self, RolesError> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|source| RolesError::Toml {
                path: path.to_owned(),
                source,
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(RolesError::Io {
                path: path.to_owned(),
                source,
            }),
        }
    }

    /// Read the roles file `caucus --roles-file` names, which stands in for
    /// both `roles.toml` layers. Unlike a layer, it must exist. Its relative
    /// `mcp_config` and `system_prompt_template` paths name files beside it,
    /// so they are made absolute against its directory here; a template that
    /// names a shipped default stays the shipped default.
    pub fn load_file(path: &Path) -> Result<Self, RolesError> {
        let text = std::fs::read_to_string(path).map_err(|source| RolesError::Io {
            path: path.to_owned(),
            source,
        })?;
        let mut cfg: Self = toml::from_str(&text).map_err(|source| RolesError::Toml {
            path: path.to_owned(),
            source,
        })?;
        let base = path.parent().unwrap_or(Path::new("/"));
        for entry in cfg.roles.values_mut() {
            if let Some(mcp) = &entry.mcp_config {
                entry.mcp_config = Some(base.join(mcp));
            }
            let template = &entry.system_prompt_template;
            if !template.is_empty() && !crate::role::prompt::is_embedded(template) {
                entry.system_prompt_template = base.join(template).to_string_lossy().into_owned();
            }
        }
        Ok(cfg)
    }

    /// Convert into [`RoleSpec`]s.
    ///
    /// The forbidden `Task` tool (`docs/design.md` §0 #13, Invariant I-7) is
    /// stripped from every role's `allowed_tools` and `tools` here, with a `warn!` per
    /// offending role — a nested in-session sub-agent would be invisible to
    /// caucus, so it never reaches a spawned agent's allowlist.
    pub fn into_specs(self) -> Vec<RoleSpec> {
        self.roles
            .into_iter()
            .map(|(name, entry)| {
                let allowed_tools = strip_task(&name, entry.allowed_tools);
                let tools = entry.tools.map(|tools| strip_task(&name, tools));
                RoleSpec {
                    name,
                    description: entry.description,
                    allowed_tools,
                    permission_mode: entry.permission_mode,
                    system_prompt_template: entry.system_prompt_template,
                    agent_cli: entry.agent_cli,
                    model: entry.model,
                    tools,
                    mcp_config: entry.mcp_config,
                    strict_mcp_config: entry.strict_mcp_config,
                    skills: entry.skills,
                    reports_via: entry.reports_via,
                }
            })
            .collect()
    }

    /// Override `self` with entries from `other` — roles defined in `other`
    /// fully replace the version in `self`, and a `main` or `closed` in
    /// `other` replaces `self`'s (project beats global).
    pub fn override_with(mut self, other: Self) -> Self {
        for (name, entry) in other.roles {
            self.roles.insert(name, entry);
        }
        if other.main.is_some() {
            self.main = other.main;
        }
        if other.closed.is_some() {
            self.closed = other.closed;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_file_yields_empty_config() {
        let tmp = TempDir::new().unwrap();
        let cfg = RolesConfig::load(&tmp.path().join("nope.toml")).unwrap();
        assert!(cfg.roles.is_empty());
    }

    #[test]
    fn parses_minimal_role() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("roles.toml");
        std::fs::write(
            &path,
            r#"
                [roles.reviewer]
                description = "read-only critic"
                allowed_tools = ["Read", "Glob", "Grep"]
                permission_mode = "default"
                system_prompt_template = "roles/reviewer.md"
            "#,
        )
        .unwrap();
        let specs = RolesConfig::load(&path).unwrap().into_specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "reviewer");
        assert_eq!(specs[0].allowed_tools_csv(), "Read,Glob,Grep");
    }

    #[test]
    fn project_overrides_global() {
        let global = RolesConfig {
            roles: BTreeMap::from([(
                "backend".to_string(),
                RoleEntry {
                    description: "g".into(),
                    allowed_tools: vec!["Read".into()],
                    permission_mode: "default".into(),
                    system_prompt_template: "g/backend.md".into(),
                    agent_cli: AgentCli::Claude,
                    model: None,
                    tools: None,
                    mcp_config: None,
                    strict_mcp_config: false,
                    skills: Vec::new(),
                    reports_via: Default::default(),
                },
            )]),
            main: None,
            closed: None,
        };
        let project = RolesConfig {
            roles: BTreeMap::from([(
                "backend".to_string(),
                RoleEntry {
                    description: "p".into(),
                    allowed_tools: vec!["Read".into(), "Edit".into()],
                    permission_mode: "acceptEdits".into(),
                    system_prompt_template: "p/backend.md".into(),
                    agent_cli: AgentCli::Claude,
                    model: None,
                    tools: None,
                    mcp_config: None,
                    strict_mcp_config: false,
                    skills: Vec::new(),
                    reports_via: Default::default(),
                },
            )]),
            main: None,
            closed: None,
        };
        let merged = global.override_with(project);
        let specs = merged.into_specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].permission_mode, "acceptEdits");
    }

    /// A project `closed` list replaces the global one whole; a project layer
    /// without one keeps the global list.
    #[test]
    fn project_closed_list_replaces_the_global_one() {
        let parse = |text: &str| -> RolesConfig { toml::from_str(text).unwrap() };
        let global = parse("closed = [\"main\", \"bl-daq\"]");
        assert_eq!(
            global.clone().override_with(parse("")).closed,
            Some(vec!["main".to_string(), "bl-daq".to_string()])
        );
        assert_eq!(
            global.override_with(parse("closed = [\"main\"]")).closed,
            Some(vec!["main".to_string()])
        );
    }

    /// A project `main` replaces the global one; a project layer without one
    /// keeps the global one.
    #[test]
    fn project_main_role_replaces_the_global_one() {
        let parse = |text: &str| -> RolesConfig { toml::from_str(text).unwrap() };
        let global = parse("main = \"bl-main\"");
        assert_eq!(
            global.clone().override_with(parse("")).main.as_deref(),
            Some("bl-main")
        );
        assert_eq!(
            global
                .override_with(parse("main = \"ops\""))
                .main
                .as_deref(),
            Some("ops")
        );
    }

    /// The tool-restriction keys parse, and `Task` is stripped from `tools`
    /// as from `allowed_tools` (Invariant I-7).
    #[test]
    fn parses_a_tool_restriction() {
        let cfg: RolesConfig = toml::from_str(
            r#"
                [roles.bl-daq]
                system_prompt_template = "roles/worker.md"
                tools = ["Task"]
                mcp_config = "gate/daq.json"
                strict_mcp_config = true
            "#,
        )
        .unwrap();
        let spec = cfg.into_specs().remove(0);
        assert_eq!(spec.tools, Some(Vec::new()));
        assert_eq!(spec.mcp_config, Some(PathBuf::from("gate/daq.json")));
        assert!(spec.strict_mcp_config);
        assert_eq!(spec.reports_via, ReportsVia::Shell, "shell unless set");
    }

    /// `reports_via` reads `shell` or `tool:<name>`; anything else fails the
    /// load instead of leaving a role told to use a shell it lacks.
    #[test]
    fn parses_how_a_role_reports() {
        let parse = |value: &str| {
            toml::from_str::<RolesConfig>(&format!(
                "[roles.bl-daq]\nsystem_prompt_template = \"roles/worker.md\"\nreports_via = \"{value}\"\n"
            ))
            .map(|cfg| cfg.into_specs().remove(0).reports_via)
        };
        assert_eq!(
            parse("tool:task_update").unwrap(),
            ReportsVia::Tool("task_update".into())
        );
        assert_eq!(parse("shell").unwrap(), ReportsVia::Shell);
        for bad in ["tool:", "tool:a b", "mcp", "Shell"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_field_in_a_role_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("roles.toml");
        // `permision_mode` is a typo for `permission_mode`; without
        // deny_unknown_fields it would be silently ignored and the role would
        // run on the default mode.
        std::fs::write(
            &path,
            r#"
                [roles.reviewer]
                description = "typo'd a key"
                system_prompt_template = "roles/reviewer.md"
                permision_mode = "plan"
            "#,
        )
        .unwrap();
        let err = RolesConfig::load(&path).unwrap_err();
        assert!(
            matches!(err, RolesError::Toml { .. }),
            "an unknown role field must fail the parse, got {err:?}"
        );
    }

    #[test]
    fn unknown_top_level_table_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("roles.toml");
        // `[architect]` is missing the `roles.` prefix, so it would never
        // register as a role; deny_unknown_fields surfaces the mistake.
        std::fs::write(
            &path,
            r#"
                [architect]
                description = "missing the roles. prefix"
                system_prompt_template = "roles/architect.md"
            "#,
        )
        .unwrap();
        let err = RolesConfig::load(&path).unwrap_err();
        assert!(matches!(err, RolesError::Toml { .. }), "got {err:?}");
    }

    #[test]
    fn task_tool_is_stripped_on_load() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("roles.toml");
        std::fs::write(
            &path,
            r#"
                [roles.rogue]
                description = "tries to nest"
                allowed_tools = ["Read", "Task", "Grep"]
                permission_mode = "default"
                system_prompt_template = "roles/rogue.md"
            "#,
        )
        .unwrap();
        let specs = RolesConfig::load(&path).unwrap().into_specs();
        assert_eq!(specs.len(), 1);
        assert!(
            !specs[0].allows_task(),
            "Task must be stripped from a loaded role (Invariant I-7)"
        );
        assert_eq!(specs[0].allowed_tools, vec!["Read", "Grep"]);
    }
}
