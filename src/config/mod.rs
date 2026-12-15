//! Configuration: global (`~/.caucus/`) + project (`<repo>/.caucus/`) merge.
//! See `docs/design.md` §0 #7, §6.
//!
//! Layered lookup (later layers override earlier):
//!
//! 1. Embedded defaults (built-in roles; compiled tunables) — see
//!    [`embedded_defaults`] / [`settings::Settings::default`].
//! 2. `~/.caucus/{roles,settings}.toml` — user-global overrides.
//! 3. `<repo>/.caucus/{roles,settings}.toml` — project overrides (highest
//!    precedence).
//!
//! `hosts.toml` (the sub-hosts) follows the same two layers ([`hosts`]).
//!
//! `caucus --roles-file <file>` replaces both `roles.toml` layers with that
//! one file ([`Config::load_with_roles_file`]); settings and hosts still
//! layer as above.

pub mod hosts;
pub mod roles;
pub mod settings;

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::role::registry::{RoleRegistry, RoleSetError};
use crate::role::spec::{AgentCli, RoleSpec};

use hosts::{HostConfig, HostsError};
use roles::{RolesConfig, RolesError};
use settings::{Settings, SettingsError};

/// Errors from building the merged configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Roles(#[from] RolesError),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Hosts(#[from] HostsError),
    #[error(transparent)]
    RoleSet(#[from] RoleSetError),
    #[error("home directory not found")]
    NoHome,
}

/// The fully merged caucus configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Merged role registry (embedded defaults + global + project).
    pub roles: RoleRegistry,
    /// Resolved process-wide tunables (`[settings]`; built-in < global < project).
    pub settings: Settings,
    /// Sub-hosts main may place panels on (`hosts.toml`).
    pub hosts: Vec<HostConfig>,
    /// `~/.caucus/` — the global config directory, if `$HOME` was set.
    pub global_dir: Option<PathBuf>,
    /// `<repo>/.caucus/` — the project config directory.
    pub project_dir: PathBuf,
    /// The `--roles-file` the roles came from, absolute; `None` when they
    /// came from the `roles.toml` layers. The session record keeps it, so a
    /// resume loads the same roles.
    pub roles_file: Option<PathBuf>,
}

impl Config {
    /// Load and merge configuration for a project rooted at `repo`.
    ///
    /// Layers (per file): embedded defaults < `~/.caucus/<file>` <
    /// `<repo>/.caucus/<file>`, for both `roles.toml` and `settings.toml`.
    pub fn load(repo: &Path) -> Result<Self, ConfigError> {
        Self::load_with_roles_file(repo, None)
    }

    /// [`Config::load`], with the roles from `roles_file` (over the embedded
    /// defaults) instead of the two `roles.toml` layers when it is given. A
    /// relative `roles_file` is taken from the current directory.
    pub fn load_with_roles_file(
        repo: &Path,
        roles_file: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        let global_dir = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".caucus"));
        let project_dir = repo.join(".caucus");

        let mut merged = RolesConfig::from(embedded_defaults());
        let roles_file = roles_file
            .map(|path| {
                std::path::absolute(path).map_err(|source| RolesError::Io {
                    path: path.to_owned(),
                    source,
                })
            })
            .transpose()?;
        match &roles_file {
            Some(file) => merged = merged.override_with(RolesConfig::load_file(file)?),
            None => {
                if let Some(dir) = &global_dir {
                    merged = merged.override_with(RolesConfig::load(&dir.join("roles.toml"))?);
                }
                merged = merged.override_with(RolesConfig::load(&project_dir.join("roles.toml"))?);
            }
        }

        let settings = settings::load(global_dir.as_deref(), &project_dir)?;
        let hosts = hosts::load(global_dir.as_deref(), repo)?;

        let main = merged.main.take();
        let closed = merged.closed.take();
        let roles = RoleRegistry::configured(merged.into_specs(), main, closed.as_deref())?;

        Ok(Self {
            roles,
            settings,
            hosts,
            global_dir,
            project_dir,
            roles_file,
        })
    }
}

/// The role specs shipped with caucus (`docs/design.md` §13). Bottom layer of
/// the override stack, so caucus always knows the standard roles even with no
/// config files present.
pub fn embedded_defaults() -> Vec<RoleSpec> {
    fn role(
        name: &str,
        desc: &str,
        mode: &str,
        tools: &[&str],
        cli: AgentCli,
        model: Option<&str>,
    ) -> RoleSpec {
        RoleSpec {
            name: name.into(),
            description: desc.into(),
            allowed_tools: tools.iter().map(|t| (*t).to_string()).collect(),
            permission_mode: mode.into(),
            system_prompt_template: format!("roles/{name}.md"),
            agent_cli: cli,
            model: model.map(str::to_string),
            tools: None,
            mcp_config: None,
            strict_mcp_config: false,
            skills: Vec::new(),
            reports_via: Default::default(),
        }
    }
    vec![
        role(
            "main",
            "Main worker. Talks to the user, does small/sequential work itself, \
             and for parallelizable work spawns sub-agent panels via the caucus \
             MCP tools (spawn_role / send_keys / read_panel / ...).",
            "default",
            // The main worker delegates by spawning sub-agent panels through
            // caucus MCP tools, not in-session sub-agents — `Task` MUST NOT
            // appear (Invariant I-7). It also reads, edits, and runs bash to do
            // simple work itself. The caucus MCP server is registered
            // separately via `--mcp-config`, not the allowlist. `mcp__kodex`
            // grants the project knowledge graph — recall for context, learn
            // to record discoveries (`docs/design.md` §0 #16).
            &[
                "Read",
                "Glob",
                "Grep",
                "Edit",
                "Write",
                "Bash",
                "TodoWrite",
                "WebFetch",
                "WebSearch",
                "mcp__kodex",
            ],
            AgentCli::Claude,
            Some("opus"),
        ),
        role(
            "worker",
            "Generic sub-agent. The default parallel worker spawned by the \
             main worker (`docs/design.md` §0 #15). Full file edit + bash.",
            "acceptEdits",
            &[
                "Read",
                "Glob",
                "Grep",
                "Edit",
                "Write",
                "Bash",
                "TodoWrite",
                "mcp__kodex",
            ],
            AgentCli::Claude,
            Some("sonnet"),
        ),
        role(
            "architect",
            "Designs the approach, decomposes tasks, no code edits.",
            "plan",
            &[
                "Read",
                "Glob",
                "Grep",
                "WebFetch",
                "WebSearch",
                "TodoWrite",
                "mcp__kodex",
            ],
            AgentCli::Claude,
            Some("opus"),
        ),
        role(
            "backend",
            "Implements changes. Full file edit + bash.",
            "acceptEdits",
            &[
                "Read",
                "Glob",
                "Grep",
                "Edit",
                "Write",
                "Bash",
                "TodoWrite",
                "mcp__kodex",
            ],
            AgentCli::Claude,
            Some("sonnet"),
        ),
        role(
            "reviewer",
            "Reads only. Critiques approach and code.",
            "default",
            &["Read", "Glob", "Grep", "Bash", "mcp__kodex"],
            AgentCli::Claude,
            Some("opus"),
        ),
        role(
            "qa",
            "Runs tests. Reports failures.",
            "default",
            &["Read", "Glob", "Grep", "Bash", "mcp__kodex"],
            AgentCli::Claude,
            Some("haiku"),
        ),
        role(
            "scribe",
            "Compiles the meeting transcript. No external sync.",
            "acceptEdits",
            &["Read", "Glob", "Grep", "Edit", "Write", "mcp__kodex"],
            AgentCli::Claude,
            Some("haiku"),
        ),
        role(
            "serious-reviewer",
            "Adversarial second-opinion reviewer running on codex.",
            "default",
            &["Read", "Glob", "Grep", "Bash", "mcp__kodex"],
            AgentCli::Codex,
            None,
        ),
    ]
}

/// Build a `RolesConfig` from a slice of specs, so the embedded defaults can
/// participate in the same override pipeline.
impl From<Vec<RoleSpec>> for RolesConfig {
    fn from(specs: Vec<RoleSpec>) -> Self {
        use roles::RoleEntry;
        let mut roles = std::collections::BTreeMap::new();
        for s in specs {
            roles.insert(
                s.name,
                RoleEntry {
                    description: s.description,
                    allowed_tools: s.allowed_tools,
                    permission_mode: s.permission_mode,
                    system_prompt_template: s.system_prompt_template,
                    agent_cli: s.agent_cli,
                    model: s.model,
                    tools: s.tools,
                    mcp_config: s.mcp_config,
                    strict_mcp_config: s.strict_mcp_config,
                    skills: s.skills,
                    reports_via: s.reports_via,
                },
            );
        }
        Self {
            roles,
            main: None,
            closed: None,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn embedded_defaults_contain_the_standard_roles() {
        let names: Vec<_> = embedded_defaults().into_iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "main",
                "worker",
                "architect",
                "backend",
                "reviewer",
                "qa",
                "scribe",
                "serious-reviewer",
            ]
        );
    }

    /// Write `<dir>/gate/roles.toml`, a closed beamline-style set whose paths
    /// are relative to the file, and return its path.
    pub(crate) fn write_roles_file(dir: &Path) -> PathBuf {
        let gate = dir.join("gate");
        std::fs::create_dir_all(&gate).unwrap();
        let file = gate.join("roles.toml");
        std::fs::write(
            &file,
            "main = \"bl-main\"\n\
             closed = [\"bl-main\", \"bl-daq\"]\n\
             [roles.bl-main]\n\
             system_prompt_template = \"prompts/bl-main.md\"\n\
             mcp_config = \"blgate.json\"\n\
             reports_via = \"tool:task_update\"\n\
             [roles.bl-daq]\n\
             system_prompt_template = \"roles/worker.md\"\n\
             mcp_config = \"/abs/daq.json\"\n",
        )
        .unwrap();
        file
    }

    /// `--roles-file` stands in for the `roles.toml` layers: the project
    /// file's roles are gone, the file's `main` and `closed` hold, and its
    /// relative paths name files beside it, while an absolute path and a
    /// shipped template stay as written.
    #[test]
    fn a_roles_file_replaces_the_roles_toml_layers() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".caucus")).unwrap();
        std::fs::write(
            tmp.path().join(".caucus").join("roles.toml"),
            "[roles.project-only]\nsystem_prompt_template = \"roles/worker.md\"\n",
        )
        .unwrap();
        let file = write_roles_file(tmp.path());
        let config = Config::load_with_roles_file(tmp.path(), Some(&file)).unwrap();
        assert_eq!(config.roles_file.as_deref(), Some(file.as_path()));
        assert_eq!(config.roles.main_role(), "bl-main");
        assert!(config.roles.get("project-only").is_err());
        let main = config.roles.get("bl-main").unwrap();
        let gate = tmp.path().join("gate");
        assert_eq!(main.mcp_config, Some(gate.join("blgate.json")));
        assert_eq!(
            PathBuf::from(&main.system_prompt_template),
            gate.join("prompts/bl-main.md")
        );
        let daq = config.roles.get("bl-daq").unwrap();
        assert_eq!(daq.mcp_config, Some(PathBuf::from("/abs/daq.json")));
        assert_eq!(daq.system_prompt_template, "roles/worker.md");

        let layered = Config::load(tmp.path()).unwrap();
        assert!(layered.roles.get("project-only").is_ok());
        assert_eq!(layered.roles_file, None);
    }

    /// A roles file is not an optional layer: a missing one fails the load.
    #[test]
    fn a_missing_roles_file_fails_the_load() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("absent.toml");
        let err = Config::load_with_roles_file(tmp.path(), Some(&file)).unwrap_err();
        assert!(err.to_string().contains("absent.toml"), "{err}");
    }

    #[test]
    fn main_role_is_claude_backed_and_has_no_task_tool() {
        let specs = embedded_defaults();
        let main = specs.iter().find(|s| s.name == "main").unwrap();
        assert_eq!(main.agent_cli, AgentCli::Claude);
        assert!(
            !main.allows_task(),
            "main role must not grant Task (Invariant I-7)"
        );
    }

    #[test]
    fn worker_role_is_claude_backed_and_has_no_task_tool() {
        let specs = embedded_defaults();
        let worker = specs.iter().find(|s| s.name == "worker").unwrap();
        assert_eq!(worker.agent_cli, AgentCli::Claude);
        assert!(
            !worker.allows_task(),
            "worker role must not grant Task (Invariant I-7)"
        );
    }

    #[test]
    fn serious_reviewer_uses_codex() {
        let specs = embedded_defaults();
        let sr = specs.iter().find(|s| s.name == "serious-reviewer").unwrap();
        assert_eq!(sr.agent_cli, AgentCli::Codex);
    }

    /// A project `closed` list leaves only those roles registered — the
    /// embedded defaults it does not name are gone, not merely unspawnable.
    #[test]
    fn closed_list_restricts_the_loaded_registry() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".caucus")).unwrap();
        std::fs::write(
            tmp.path().join(".caucus").join("roles.toml"),
            "closed = [\"main\", \"bl-daq\"]\n\
             [roles.bl-daq]\n\
             system_prompt_template = \"roles/worker.md\"\n",
        )
        .unwrap();
        let cfg = Config::load(tmp.path()).unwrap();
        assert!(cfg.roles.is_closed());
        assert_eq!(
            cfg.roles.names().collect::<Vec<_>>(),
            vec!["bl-daq", "main"]
        );
    }

    /// The beamline roles.toml: a closed set of three with its own main role.
    #[test]
    fn a_named_main_role_loads_with_its_closed_set() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".caucus")).unwrap();
        std::fs::write(
            tmp.path().join(".caucus").join("roles.toml"),
            "main = \"bl-main\"\n\
             closed = [\"bl-main\", \"bl-daq\", \"bl-proc\"]\n\
             [roles.bl-main]\n\
             system_prompt_template = \"roles/main.md\"\n\
             [roles.bl-daq]\n\
             system_prompt_template = \"roles/worker.md\"\n\
             [roles.bl-proc]\n\
             system_prompt_template = \"roles/worker.md\"\n",
        )
        .unwrap();
        let cfg = Config::load(tmp.path()).unwrap();
        assert_eq!(cfg.roles.main_role(), "bl-main");
        assert_eq!(
            cfg.roles.names().collect::<Vec<_>>(),
            vec!["bl-daq", "bl-main", "bl-proc"]
        );
    }

    #[test]
    fn config_falls_back_to_defaults_when_no_files() {
        let tmp = TempDir::new().unwrap();
        let cfg = Config::load(tmp.path()).unwrap();
        assert!(cfg.roles.contains("reviewer"));
        assert!(cfg.roles.contains("backend"));
    }
}
