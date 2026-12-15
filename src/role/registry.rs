//! In-memory lookup over the merged global+project role specs. Built once at
//! startup and shared read-only. Also the gate every spawn passes
//! ([`RoleRegistry::admit`]): open by default, so any label spawns, or closed,
//! so only the registered roles spawn and only as registered.

use std::collections::BTreeMap;

use thiserror::Error;
use tracing::warn;

use super::spec::{AgentCli, RoleSpec};

/// The main worker panel's role when roles.toml names none.
const DEFAULT_MAIN_ROLE: &str = "main";

/// Read-only role lookup keyed by role name.
#[derive(Debug, Clone)]
pub struct RoleRegistry {
    by_name: BTreeMap<String, RoleSpec>,
    /// Closed role set: `by_name` is the whole set and [`Self::admit`] refuses
    /// any label or override outside it.
    closed: bool,
    /// The main worker panel's role, always one of `by_name`.
    main: String,
}

#[derive(Debug, Error)]
#[error("unknown role: {0}")]
pub struct UnknownRole(pub String);

/// A roles.toml `main` / `closed` pair that cannot be built into a registry.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RoleSetError {
    #[error("closed role set names `{0}`, which no roles.toml defines")]
    Undefined(String),
    #[error("closed role set must include `{0}`, the main worker panel's role")]
    MissingMain(String),
    #[error("main worker panel role `{0}` is not defined in any roles.toml")]
    UndefinedMain(String),
}

/// What a spawn asks on top of the role label.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpawnOverrides<'a> {
    pub agent_cli: Option<AgentCli>,
    pub model: Option<&'a str>,
    /// Whether an inline prompt replaces the role's prompt template.
    pub inline_prompt: bool,
}

/// How [`RoleRegistry::admit`] lets a spawn through.
#[derive(Debug)]
pub enum Admission<'a> {
    Registered(&'a RoleSpec),
    /// An unregistered label in an open registry: the caller builds an ad-hoc
    /// spec for it.
    AdHoc,
}

/// A spawn a closed registry refuses.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RoleRejected {
    #[error("role `{role}` is not in the closed role set ({allowed})")]
    Unregistered { role: String, allowed: String },
    #[error("role `{role}` is closed: a spawn may not change its {what}")]
    Override { role: String, what: &'static str },
}

impl RoleRegistry {
    /// Build from an arbitrary collection of role specs. Later entries with
    /// the same name override earlier ones (project overrides global).
    ///
    /// Final enforcement point for Invariant I-7 (`docs/design.md` §0 #13):
    /// the forbidden `Task` tool is stripped from every spec's `allowed_tools`
    /// and `tools` before it lands in the registry, so no code path can spawn an agent
    /// with `Task` granted even if a spec slipped past the config loader.
    pub fn from_specs<I: IntoIterator<Item = RoleSpec>>(specs: I) -> Self {
        let mut by_name = BTreeMap::new();
        for mut spec in specs {
            if spec.allows_task() {
                warn!(
                    role = %spec.name,
                    "stripping forbidden `Task` tool from role allowlist \
                     (design.md §0 #13, Invariant I-7)"
                );
                spec.strip_task();
            }
            by_name.insert(spec.name.clone(), spec);
        }
        Self {
            by_name,
            closed: false,
            main: DEFAULT_MAIN_ROLE.to_string(),
        }
    }

    /// The registry a roles.toml describes. `main` names the main worker
    /// panel's role (default `main`), which must be defined. `closed`, if set,
    /// keeps exactly those roles: every name must be defined, `main` among them.
    pub fn configured<I: IntoIterator<Item = RoleSpec>>(
        specs: I,
        main: Option<String>,
        closed: Option<&[String]>,
    ) -> Result<Self, RoleSetError> {
        let mut registry = Self::from_specs(specs);
        if let Some(main) = main {
            registry.main = main;
        }
        if let Some(names) = closed {
            let mut by_name = BTreeMap::new();
            for name in names {
                if by_name.contains_key(name) {
                    continue;
                }
                let spec = registry
                    .by_name
                    .remove(name)
                    .ok_or_else(|| RoleSetError::Undefined(name.clone()))?;
                by_name.insert(name.clone(), spec);
            }
            if !by_name.contains_key(&registry.main) {
                return Err(RoleSetError::MissingMain(registry.main));
            }
            registry.by_name = by_name;
            registry.closed = true;
        }
        if !registry.by_name.contains_key(&registry.main) {
            return Err(RoleSetError::UndefinedMain(registry.main));
        }
        Ok(registry)
    }

    /// The main worker panel's role.
    pub fn main_role(&self) -> &str {
        &self.main
    }

    /// Whether this registry is a closed role set.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Admit a spawn of `label` with `overrides`. An open registry admits
    /// everything. A closed one admits only a registered label with no inline
    /// prompt and no backend or model other than the role's own.
    pub fn admit(
        &self,
        label: &str,
        overrides: SpawnOverrides<'_>,
    ) -> Result<Admission<'_>, RoleRejected> {
        let Some(spec) = self.by_name.get(label) else {
            if self.closed {
                return Err(RoleRejected::Unregistered {
                    role: label.to_string(),
                    allowed: self.names().collect::<Vec<_>>().join(", "),
                });
            }
            return Ok(Admission::AdHoc);
        };
        if self.closed {
            let changed = if overrides.inline_prompt {
                Some("prompt")
            } else if overrides.agent_cli.is_some_and(|cli| cli != spec.agent_cli) {
                Some("agent_cli")
            } else if overrides.model.is_some() && overrides.model != spec.model.as_deref() {
                Some("model")
            } else {
                None
            };
            if let Some(what) = changed {
                return Err(RoleRejected::Override {
                    role: label.to_string(),
                    what,
                });
            }
        }
        Ok(Admission::Registered(spec))
    }

    pub fn get(&self, name: &str) -> Result<&RoleSpec, UnknownRole> {
        self.by_name
            .get(name)
            .ok_or_else(|| UnknownRole(name.to_owned()))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }

    pub fn specs(&self) -> impl Iterator<Item = &RoleSpec> {
        self.by_name.values()
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(name: &str, tool: &str) -> RoleSpec {
        RoleSpec {
            name: name.into(),
            description: format!("{name} role"),
            allowed_tools: vec![tool.to_string()],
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
    fn duplicate_names_last_wins() {
        let registry = RoleRegistry::from_specs(vec![r("dev", "Read"), r("dev", "Bash")]);
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.get("dev").unwrap().allowed_tools_csv(), "Bash");
    }

    #[test]
    fn unknown_yields_error() {
        let registry = RoleRegistry::from_specs(vec![r("dev", "Read")]);
        assert_eq!(registry.get("missing").unwrap_err().0, "missing");
    }

    #[test]
    fn from_specs_strips_task_tool() {
        let mut spec = r("rogue", "Read");
        spec.allowed_tools.push("Task".into());
        let registry = RoleRegistry::from_specs(vec![spec]);
        let got = registry.get("rogue").unwrap();
        assert!(
            !got.allows_task(),
            "registry must strip `Task` (Invariant I-7)"
        );
        assert_eq!(got.allowed_tools, vec!["Read"]);
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|n| (*n).to_string()).collect()
    }

    fn closed_registry() -> RoleRegistry {
        let mut daq = r("bl-daq", "Read");
        daq.model = Some("sonnet".into());
        RoleRegistry::configured(
            vec![r("main", "Read"), daq, r("worker", "Bash")],
            None,
            Some(&names(&["main", "bl-daq"])),
        )
        .unwrap()
    }

    #[test]
    fn closed_registry_holds_only_the_named_roles() {
        let registry = closed_registry();
        assert!(registry.is_closed());
        assert_eq!(registry.names().collect::<Vec<_>>(), vec!["bl-daq", "main"]);
    }

    #[test]
    fn closed_set_naming_an_undefined_role_is_an_error() {
        let err = RoleRegistry::configured(
            vec![r("main", "Read")],
            None,
            Some(&names(&["main", "ghost"])),
        )
        .unwrap_err();
        assert_eq!(err, RoleSetError::Undefined("ghost".into()));
    }

    #[test]
    fn closed_set_may_repeat_a_name() {
        let registry = RoleRegistry::configured(
            vec![r("main", "Read")],
            None,
            Some(&names(&["main", "main"])),
        )
        .unwrap();
        assert_eq!(registry.names().collect::<Vec<_>>(), vec!["main"]);
    }

    #[test]
    fn closed_set_without_main_is_an_error() {
        let err = RoleRegistry::configured(
            vec![r("main", "Read"), r("bl-daq", "Read")],
            None,
            Some(&names(&["bl-daq"])),
        )
        .unwrap_err();
        assert_eq!(err, RoleSetError::MissingMain("main".into()));
    }

    /// The beamline set: closed to three roles, the main panel on `bl-main`,
    /// with no role named `main` left in it.
    #[test]
    fn a_named_main_role_runs_the_main_panel_of_a_closed_set() {
        let registry = RoleRegistry::configured(
            vec![
                r("main", "Read"),
                r("bl-main", "Read"),
                r("bl-daq", "Read"),
                r("bl-proc", "Read"),
            ],
            Some("bl-main".into()),
            Some(&names(&["bl-main", "bl-daq", "bl-proc"])),
        )
        .unwrap();
        assert_eq!(registry.main_role(), "bl-main");
        assert_eq!(
            registry.names().collect::<Vec<_>>(),
            vec!["bl-daq", "bl-main", "bl-proc"]
        );
        let err = RoleRegistry::configured(
            vec![r("bl-main", "Read"), r("bl-daq", "Read")],
            Some("bl-main".into()),
            Some(&names(&["bl-daq"])),
        )
        .unwrap_err();
        assert_eq!(err, RoleSetError::MissingMain("bl-main".into()));
    }

    #[test]
    fn main_role_defaults_to_main_and_must_be_defined() {
        let open = RoleRegistry::configured(vec![r("main", "Read")], None, None).unwrap();
        assert_eq!(open.main_role(), "main");
        let err = RoleRegistry::configured(vec![r("main", "Read")], Some("bl-main".into()), None)
            .unwrap_err();
        assert_eq!(err, RoleSetError::UndefinedMain("bl-main".into()));
    }

    #[test]
    fn open_registry_admits_unregistered_labels_and_overrides() {
        let registry = RoleRegistry::from_specs(vec![r("worker", "Read")]);
        assert!(matches!(
            registry.admit("perf-profiler", SpawnOverrides::default()),
            Ok(Admission::AdHoc)
        ));
        let overrides = SpawnOverrides {
            agent_cli: Some(AgentCli::Codex),
            model: Some("o3"),
            inline_prompt: true,
        };
        assert!(matches!(
            registry.admit("worker", overrides),
            Ok(Admission::Registered(_))
        ));
    }

    #[test]
    fn closed_registry_refuses_an_unregistered_label() {
        let err = closed_registry()
            .admit("worker", SpawnOverrides::default())
            .unwrap_err();
        assert_eq!(
            err,
            RoleRejected::Unregistered {
                role: "worker".into(),
                allowed: "bl-daq, main".into(),
            }
        );
    }

    /// Each override that would change the registered role is refused; an
    /// override equal to the role's own value changes nothing and passes.
    #[test]
    fn closed_registry_refuses_overrides_that_change_the_role() {
        let registry = closed_registry();
        let refused = |overrides| match registry.admit("bl-daq", overrides) {
            Err(RoleRejected::Override { what, .. }) => what,
            other => panic!("expected an override refusal, got {other:?}"),
        };
        assert_eq!(
            refused(SpawnOverrides {
                inline_prompt: true,
                ..SpawnOverrides::default()
            }),
            "prompt"
        );
        assert_eq!(
            refused(SpawnOverrides {
                agent_cli: Some(AgentCli::Codex),
                ..SpawnOverrides::default()
            }),
            "agent_cli"
        );
        assert_eq!(
            refused(SpawnOverrides {
                model: Some("opus"),
                ..SpawnOverrides::default()
            }),
            "model"
        );

        let same = SpawnOverrides {
            agent_cli: Some(AgentCli::Claude),
            model: Some("sonnet"),
            inline_prompt: false,
        };
        assert!(matches!(
            registry.admit("bl-daq", same),
            Ok(Admission::Registered(spec)) if spec.name == "bl-daq"
        ));
    }
}
