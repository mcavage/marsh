//! The agent skills folders and instructions a Kit's descriptor declares,
//! delivered to nested jobs (`docs/design/processes.md` s9).
//!
//! Stock SBX prepares each `agent-skills@1` folder in the outer sandbox
//! container: links to the Kit's bundled `agent-skill@1` entries and to the
//! user's shared skills store (`sbx skills add`, per `skills.defaultMode`).
//! marsh jobs run in a nested container from the same image, so the runtime
//! binds those folders, and the store they link into, read-only where the
//! job's agent reads them (a folder in the image's home moves to the job's
//! HOME). Stock SBX writes `agent-context@*` into the agent's own home, which
//! marsh's selected-home jobs do not use, so marsh appends those bodies to
//! `/run/marsh/context.md`. A kit set's build has already composed its
//! components' entries into one descriptor (the
//! `vnd.docker.sandbox.kit.descriptor` manifest annotation), with content
//! files at absolute paths inside the image.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// The manifest annotation that carries a v3 Kit's descriptor.
pub const DESCRIPTOR_ANNOTATION: &str = "vnd.docker.sandbox.kit.descriptor";

const MAX_DESTINATIONS: usize = 8;
/// An `agent-sessions@1` config, serialized (it is shown by `marsh status`).
const SESSIONS_BYTES: usize = 4 * 1024;
const MAX_CONTEXTS: usize = 16;
/// Bytes of one inline instruction body or file read for `context.md`.
pub const MAX_CONTEXT_BYTES: usize = 64 * 1024;

/// What one Kit image asks marsh to deliver into its jobs.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KitAssets {
    /// `agent-skills@1` paths: where the Kit's agent reads skills.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_destinations: Vec<PathBuf>,
    /// `agent-context` bodies, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contexts: Vec<KitContext>,
}

/// One instruction body: inline text, or a file inside the image.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum KitContext {
    Text(String),
    File(PathBuf),
}

impl KitAssets {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skill_destinations.is_empty() && self.contexts.is_empty()
    }

    /// Reads the assets from a descriptor (the annotation's JSON).
    /// Capabilities marsh does not deliver are ignored; malformed entries for
    /// the two it does are refused.
    ///
    /// # Errors
    /// Returns a description of the first invalid entry.
    pub fn from_descriptor(descriptor: &str) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_str(descriptor)
            .map_err(|error| format!("Kit descriptor is not JSON: {error}"))?;
        let mut assets = Self::default();
        let Some(capabilities) = value.get("capabilities") else {
            return Ok(assets);
        };
        let capabilities = capabilities
            .as_array()
            .ok_or("Kit descriptor capabilities is not a list")?;
        for (index, capability) in capabilities.iter().enumerate() {
            let kind = capability.get("type").and_then(|kind| kind.as_str());
            let config = capability.get("config");
            let field = |name: &str| {
                config
                    .and_then(|config| config.get(name))
                    .and_then(|value| value.as_str())
            };
            let invalid = |what: &str| format!("Kit capability {index} ({kind:?}): {what}");
            match kind {
                Some("com.docker.sandbox/agent-skills@1") => {
                    let path = field("path").ok_or_else(|| invalid("missing path"))?;
                    let path = PathBuf::from(path);
                    if !skill_destination_shape(&path) {
                        return Err(invalid("unsupported skills path"));
                    }
                    if !assets.skill_destinations.contains(&path) {
                        assets.skill_destinations.push(path);
                    }
                }
                Some(
                    "com.docker.sandbox/agent-context@1" | "com.docker.sandbox/agent-context@2",
                ) => {
                    if let Some(text) = field("content") {
                        if text.len() > MAX_CONTEXT_BYTES {
                            return Err(invalid("context is too large"));
                        }
                        assets.contexts.push(KitContext::Text(text.to_owned()));
                    } else if let Some(file) = field("contentFile") {
                        let file = PathBuf::from(file);
                        if !canonical_absolute(&file) {
                            return Err(invalid("contentFile is not absolute and canonical"));
                        }
                        assets.contexts.push(KitContext::File(file));
                    } else {
                        return Err(invalid("missing content"));
                    }
                }
                _ => {}
            }
        }
        if assets.skill_destinations.len() > MAX_DESTINATIONS
            || assets.contexts.len() > MAX_CONTEXTS
        {
            return Err("Kit declares too many skills folders or instructions".into());
        }
        Ok(assets)
    }
}

/// A Kit's `com.docker.sandbox/acp@1` adapter: how to start its agent as an
/// ACP server on stdio. A string command runs through `/bin/sh -c`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AcpAdapter {
    pub agent: String,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u64>,
}

/// What a Kit declares about agent sessions and its jobs: its ACP adapter,
/// its `agent-sessions@1` verbs, and whether its jobs get the selected home,
/// from the composed descriptor (kit sets, mixins, and capability groups
/// included).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KitAgent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp: Option<AcpAdapter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<serde_json::Value>,
    /// `org.marsh/home@1` with `mount: none`: the selected home is never
    /// mounted into this Kit's VM or its jobs, however they are started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_home: bool,
    /// `org.marsh/docker-inference@1`: marsh composes its built-in Docker
    /// Inference mixin (`inference.docker.com` + `sbx-login`) onto this Kit's
    /// VM unless one of the user's `sbxenv` mixins already owns `sbx-login`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub docker_inference: bool,
    /// The credential services it declares (`credential@1` `service`, e.g.
    /// `anthropic`), sorted: the model vendors it can reach when the host
    /// holds that credential (`marsh config peer-review on`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    /// For each credential service, the hosts the Kit both allows
    /// (`network-policy@1` `runtime.allow`) and has the service's key injected
    /// for (`credential@1` `apiKey.inject[].domain`): where the key can
    /// actually be used (`marsh config peer-review on` trusts a
    /// multi-provider agent only there).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reaches: BTreeMap<String, Vec<String>>,
    /// The effective names of its bundled skills (`agent-skill@1`: `name`,
    /// else the source's last component), sorted. Stock SBX refuses to
    /// create its VM while the shared store holds one of these names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
}

/// marsh's own capability: the agent's model option for `task(model)`,
/// `config.args` with a `{{.Model}}` placeholder (`docs/peer-review.md`).
/// Stock SBX rejects unknown `agent-sessions@1` keys, so it lives here;
/// marsh shows it as `model` in the agent's session verbs.
pub const AGENT_MODEL_CAPABILITY: &str = "org.marsh/agent-model@1";

/// `org.marsh/agent-model@1` `services: ["*"]` marks a multi-provider agent
/// (Pi): it reaches every vendor whose key the host holds, and takes
/// `provider/model` ids. It appears as this entry in `KitAgent::services`.
pub const ANY_PROVIDER: &str = "*";

/// marsh's own capability: which of the session's mounts a Kit's jobs get.
pub const HOME_CAPABILITY: &str = "org.marsh/home@1";

/// marsh's own capability: opt into marsh's built-in Docker Inference mixin
/// (`inference.docker.com:443` + `sbx-login`) when no user `sbxenv` mixin
/// already owns the `sbx-login` credential.
pub const DOCKER_INFERENCE_CAPABILITY: &str = "org.marsh/docker-inference@1";

/// `claude`, `com.docker.kit/claude`, and `claude@2.1.3` name one agent.
fn agent_name(name: &str) -> String {
    let name = name.split('@').next().unwrap_or_default();
    name.strip_prefix("com.docker.kit/")
        .unwrap_or(name)
        .to_ascii_lowercase()
}

/// `org.marsh/agent-model@1` `args`: 1-8 non-empty strings, one with the
/// `{{.Model}}` placeholder.
/// Whether the model capability's `services` marks a multi-provider agent:
/// only `["*"]` is accepted.
fn any_provider(config: &serde_json::Value) -> Result<bool, String> {
    match config.get("services") {
        None => Ok(false),
        Some(services) if *services == serde_json::json!([ANY_PROVIDER]) => Ok(true),
        Some(_) => Err(format!(
            "{AGENT_MODEL_CAPABILITY}: services must be [\"{ANY_PROVIDER}\"]"
        )),
    }
}

/// An `agent-skill@1`'s effective name: `name`, else the source's last
/// component.
fn bundled_skill_name(config: &serde_json::Value) -> Option<&str> {
    config
        .get("name")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            config
                .get("path")
                .and_then(serde_json::Value::as_str)
                .and_then(|path| path.rsplit('/').next())
        })
        .filter(|name| !name.is_empty() && name.len() <= 255)
}

/// Whether `org.marsh/home@1` says the selected home is never mounted.
fn home_mount_none(config: &serde_json::Value) -> Result<bool, String> {
    match config.get("mount").and_then(serde_json::Value::as_str) {
        Some("none") => Ok(true),
        Some("selected") => Ok(false),
        _ => Err(format!(
            "{HOME_CAPABILITY}: mount must be \"none\" or \"selected\""
        )),
    }
}

/// The hosts of a `network-policy@1` `runtime.allow` list (ports dropped).
fn allowed_hosts(config: &serde_json::Value) -> Vec<String> {
    config["runtime"]["allow"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(|entry| {
            entry
                .rsplit_once(':')
                .map_or(entry, |(host, _)| host)
                .to_owned()
        })
        .collect()
}

/// A `credential@1`'s `(service, domain)` for each `apiKey.inject` rule.
fn injected_hosts(config: &serde_json::Value) -> Vec<(String, String)> {
    let Some(service) = config.get("service").and_then(serde_json::Value::as_str) else {
        return Vec::new();
    };
    config["apiKey"]["inject"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|rule| rule["domain"].as_str())
        .map(|domain| (service.to_owned(), domain.to_owned()))
        .collect()
}

fn reaches(
    allowed: &BTreeSet<String>,
    injected: Vec<(String, String)>,
) -> BTreeMap<String, Vec<String>> {
    let mut found = BTreeMap::<String, Vec<String>>::new();
    for (service, domain) in injected {
        let hosts = found.entry(service).or_default();
        if allowed.contains(&domain) && !hosts.contains(&domain) {
            hosts.push(domain);
        }
    }
    found.retain(|_, hosts| !hosts.is_empty());
    found
}

fn model_option(config: &serde_json::Value) -> Result<serde_json::Value, String> {
    let placeholder = crate::process::MODEL_PLACEHOLDER;
    config
        .get("args")
        .and_then(serde_json::Value::as_array)
        .filter(|args| {
            (1..=8).contains(&args.len())
                && args.iter().all(|arg| {
                    arg.as_str()
                        .is_some_and(|arg| !arg.is_empty() && arg.len() <= 256)
                })
                && args
                    .iter()
                    .any(|arg| arg.as_str().is_some_and(|arg| arg.contains(placeholder)))
        })
        .map(|args| serde_json::Value::Array(args.clone()))
        .ok_or_else(|| {
            format!("{AGENT_MODEL_CAPABILITY}: args must be 1-8 strings, one with {placeholder}")
        })
}

/// marsh's own options join the session verbs as `model` and `usage`.
fn marsh_options(
    sessions: &mut Option<serde_json::Value>,
    model: Option<serde_json::Value>,
    usage: Option<crate::usage::UsageOption>,
) {
    if let Some(serde_json::Value::Object(verbs)) = sessions {
        if let Some(args) = model {
            verbs.insert("model".into(), args);
        }
        if let Some(option) = usage {
            verbs.insert("usage".into(), serde_json::json!(option));
        }
    }
}

impl KitAgent {
    /// Reads `acp@1` and `agent-sessions@1` from a descriptor (JSON). Entries
    /// with no agent or no command are not adapters. When a descriptor
    /// declares several, the one for an agent it `provides` wins.
    ///
    /// # Errors
    /// Returns why the descriptor or an adapter is malformed.
    #[allow(clippy::too_many_lines)]
    pub fn from_descriptor(descriptor: &serde_json::Value) -> Result<Self, String> {
        fn walk<'a>(capabilities: &'a serde_json::Value, found: &mut Vec<&'a serde_json::Value>) {
            for capability in capabilities.as_array().into_iter().flatten() {
                match capability
                    .get("group")
                    .and_then(|group| group.get("capabilities"))
                {
                    Some(members) => walk(members, found),
                    None => found.push(capability),
                }
            }
        }
        let mut capabilities = Vec::new();
        if let Some(list) = descriptor.get("capabilities") {
            walk(list, &mut capabilities);
        }
        let provided = descriptor
            .get("provides")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(agent_name)
            .collect::<Vec<_>>();
        let mut agent = Self::default();
        let mut adapters = Vec::new();
        let mut sessions = Vec::new();
        let mut model_args = None;
        let mut usage_option = None;
        let mut multi_provider = false;
        let mut allowed = BTreeSet::new();
        let mut injected = Vec::<(String, String)>::new();
        for capability in capabilities {
            let config = capability.get("config").cloned().unwrap_or_default();
            match capability.get("type").and_then(serde_json::Value::as_str) {
                Some("com.docker.sandbox/acp@1") => {
                    if let Some(adapter) = AcpAdapter::from_config(&config)? {
                        adapters.push(adapter);
                    }
                }
                Some("com.docker.sandbox/agent-sessions@1") => {
                    if serde_json::to_vec(&config)
                        .map_or(true, |bytes| bytes.len() > SESSIONS_BYTES)
                    {
                        return Err(format!(
                            "agent-sessions@1: config is over {SESSIONS_BYTES} bytes"
                        ));
                    }
                    sessions.push(config);
                }
                Some(AGENT_MODEL_CAPABILITY) => {
                    model_args = Some(model_option(&config)?);
                    multi_provider = multi_provider || any_provider(&config)?;
                }
                Some(crate::usage::AGENT_USAGE_CAPABILITY) => {
                    usage_option = Some(crate::usage::UsageOption::from_config(&config)?);
                }
                Some("com.docker.sandbox/network-policy@1") => {
                    allowed.extend(allowed_hosts(&config));
                }
                Some("com.docker.sandbox/credential@1") => {
                    injected.extend(injected_hosts(&config));
                    if let Some(service) = config
                        .get("service")
                        .and_then(serde_json::Value::as_str)
                        .filter(|service| !service.is_empty() && service.len() <= 64)
                        && !agent.services.iter().any(|known| known == service)
                    {
                        agent.services.push(service.to_owned());
                    }
                }
                Some("com.docker.sandbox/agent-skill@1") => {
                    agent
                        .skills
                        .extend(bundled_skill_name(&config).map(str::to_owned));
                }
                // Any component of a set may narrow; none can widen back.
                Some(HOME_CAPABILITY) => agent.no_home |= home_mount_none(&config)?,
                Some(DOCKER_INFERENCE_CAPABILITY) => agent.docker_inference = true,
                _ => {}
            }
        }
        agent.reaches = reaches(&allowed, injected);
        if multi_provider {
            agent.services.push(ANY_PROVIDER.to_owned());
        }
        agent.services.sort();
        agent.skills.sort();
        agent.skills.dedup();
        agent.acp = adapters
            .iter()
            .find(|adapter| provided.contains(&agent_name(&adapter.agent)))
            .or_else(|| adapters.first())
            .cloned();
        // Session verbs belong to the selected agent: the declaration naming
        // it (`agent`), or the only one when the Kit has at most one adapter.
        let selected = agent.acp.as_ref().map(|adapter| agent_name(&adapter.agent));
        agent.sessions = sessions
            .iter()
            .find(|config| {
                config
                    .get("agent")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| Some(agent_name(name)) == selected)
            })
            .or_else(|| (sessions.len() == 1 && adapters.len() <= 1).then(|| &sessions[0]))
            .cloned();
        marsh_options(&mut agent.sessions, model_args, usage_option);
        Ok(agent)
    }
}

impl AcpAdapter {
    /// One `acp@1` capability's config; `None` without an agent or command.
    fn from_config(config: &serde_json::Value) -> Result<Option<Self>, String> {
        let command = match config.get("command") {
            Some(serde_json::Value::String(line)) if !line.trim().is_empty() => {
                vec!["/bin/sh".into(), "-c".into(), line.clone()]
            }
            Some(serde_json::Value::Array(words)) if !words.is_empty() => words
                .iter()
                .map(|word| word.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or("acp@1: command words must be strings")?,
            _ => return Ok(None),
        };
        let Some(name) = config.get("agent").and_then(serde_json::Value::as_str) else {
            return Ok(None);
        };
        if command.len() > 64
            || command
                .iter()
                .any(|word| word.len() > 4096 || word.contains('\0'))
        {
            return Err("acp@1: command is too long or contains NUL".into());
        }
        let env: std::collections::BTreeMap<String, String> = match config.get("env") {
            None => std::collections::BTreeMap::new(),
            Some(env) => serde_json::from_value(env.clone())
                .map_err(|_| "acp@1: env must map names to strings")?,
        };
        // Bounded like any exported environment (count, names,
        // bytes), and never one marsh sets itself.
        let exported = env
            .iter()
            .map(|(name, value)| (name.clone(), value.as_bytes().to_vec()))
            .collect();
        // Name the variable a Kit may not set (`DOCKER_*` among them, SEC-08).
        if let Some(name) = env.keys().find(|name| {
            crate::reserved_exported_environment_name(name)
                || crate::placement_bound_environment_name(name)
        }) {
            let shown: String = name.chars().take(64).collect();
            return Err(format!(
                "marsh: acp@1: env {shown} is reserved: marsh sets it, a Kit cannot"
            ));
        }
        if crate::validate_exported_environment(&exported).is_err() {
            return Err("acp@1: env has an invalid or oversized entry".into());
        }
        Ok(Some(Self {
            agent: name.to_owned(),
            command,
            env,
            protocol_version: config
                .get("protocolVersion")
                .and_then(serde_json::Value::as_u64),
        }))
    }
}

fn canonical_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path != Path::new("/")
        && path.to_str().is_some_and(|text| !text.ends_with('/'))
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

/// A skills destination marsh may bind: canonical, and outside the paths the
/// runtime and the job capability own.
fn skill_destination_shape(path: &Path) -> bool {
    canonical_absolute(path)
        && ![
            "/run", "/var/run", "/proc", "/sys", "/dev", "/etc", "/usr", "/bin", "/sbin", "/lib",
            "/tmp",
        ]
        .iter()
        .any(|reserved| {
            let reserved = Path::new(reserved);
            path.starts_with(reserved) || reserved.starts_with(path)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SET: &str = r#"{"schemaVersion":"3","kind":"workload","capabilities":[
        {"type":"com.docker.sandbox/sbx@1"},
        {"type":"com.docker.sandbox/agent-skills@1","config":{"path":"/opt/pix/kit-skills"}},
        {"type":"com.docker.sandbox/agent-skill@1","config":{"path":"/opt/docker/skills/hello"}},
        {"type":"com.docker.sandbox/agent-skill@1","optional":true,
         "config":{"path":"/opt/docker/skills/x","name":"renamed"}},
        {"type":"com.docker.sandbox/agent-context@1",
         "config":{"contentFile":"/usr/share/sandbox/kit/set/context.md"}},
        {"type":"com.docker.sandbox/agent-context@2","config":{"content":"inline"}}
    ]}"#;

    #[test]
    fn reads_a_composed_set() {
        let assets = KitAssets::from_descriptor(SET).unwrap();
        assert_eq!(
            assets.skill_destinations,
            [PathBuf::from("/opt/pix/kit-skills")]
        );
        assert_eq!(
            assets.contexts,
            [
                KitContext::File("/usr/share/sandbox/kit/set/context.md".into()),
                KitContext::Text("inline".into()),
            ]
        );
    }

    #[test]
    fn a_descriptor_without_these_capabilities_is_empty() {
        assert!(
            KitAssets::from_descriptor(r#"{"kind":"workload"}"#)
                .unwrap()
                .is_empty()
        );
        assert!(
            KitAssets::from_descriptor(
                r#"{"capabilities":[{"type":"com.docker.sandbox/network@1","config":{}}]}"#
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn refuses_unsafe_entries() {
        for capability in [
            r#"{"type":"com.docker.sandbox/agent-skills@1","config":{"path":"/run/marsh/x"}}"#,
            r#"{"type":"com.docker.sandbox/agent-skills@1","config":{"path":"/"}}"#,
            r#"{"type":"com.docker.sandbox/agent-skills@1","config":{"path":"/opt/../run"}}"#,
            r#"{"type":"com.docker.sandbox/agent-skills@1","config":{"path":"relative"}}"#,
            r#"{"type":"com.docker.sandbox/agent-context@1","config":{"contentFile":"./c.md"}}"#,
            r#"{"type":"com.docker.sandbox/agent-context@1","config":{}}"#,
        ] {
            let descriptor = format!(r#"{{"capabilities":[{capability}]}}"#);
            assert!(
                KitAssets::from_descriptor(&descriptor).is_err(),
                "{capability}"
            );
        }
        assert!(KitAssets::from_descriptor("not json").is_err());
    }

    #[test]
    fn a_home_declaration_only_narrows_and_is_validated() {
        let home = |mount: serde_json::Value| {
            serde_json::json!({"capabilities": [
                {"type": "com.docker.sandbox/sbx@1"},
                {"group": {"capabilities": [{"type": HOME_CAPABILITY, "config": {"mount": mount}}]}}
            ]})
        };
        assert!(
            KitAgent::from_descriptor(&home("none".into()))
                .unwrap()
                .no_home
        );
        assert!(
            !KitAgent::from_descriptor(&home("selected".into()))
                .unwrap()
                .no_home
        );
        assert!(
            !KitAgent::from_descriptor(&serde_json::json!({}))
                .unwrap()
                .no_home
        );
        // A set whose components disagree keeps the narrower declaration.
        let set = serde_json::json!({"capabilities": [
            {"type": HOME_CAPABILITY, "config": {"mount": "none"}},
            {"type": HOME_CAPABILITY, "config": {"mount": "selected"}}
        ]});
        assert!(KitAgent::from_descriptor(&set).unwrap().no_home);
        for bad in [
            serde_json::json!("read_only"),
            serde_json::json!(false),
            serde_json::Value::Null,
        ] {
            assert!(
                KitAgent::from_descriptor(&home(bad.clone())).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn names_the_bundled_skills_as_stock_sbx_exposes_them() {
        let mut descriptor: serde_json::Value = serde_json::from_str(SET).unwrap();
        descriptor["capabilities"].as_array_mut().unwrap().push(
            serde_json::json!({"group": {"capabilities": [
                {"type": "com.docker.sandbox/agent-skill@1",
                 "config": {"path": "/opt/team/skills/account-brief"}}
            ]}}),
        );
        assert_eq!(
            KitAgent::from_descriptor(&descriptor).unwrap().skills,
            ["account-brief", "hello", "renamed"]
        );
    }

    #[test]
    fn reads_the_provided_agents_adapter_from_groups_and_mixins() {
        let descriptor = serde_json::json!({
            "kind": "workload",
            "provides": ["com.docker.kit/codex@0.1"],
            "capabilities": [
                {"type": "com.docker.sandbox/acp@1", "config": {"agent": "claude", "command": ["claude-agent-acp"]}},
                {"group": {"capabilities": [
                    {"type": "com.docker.sandbox/acp@1", "config": {"agent": "com.docker.kit/codex", "command": "codex-acp --x", "env": {"A": "1"}, "protocolVersion": 1}},
                    {"type": "com.docker.sandbox/agent-sessions@1", "config": {"agent": "claude", "list": "c"}},
                    {"type": "com.docker.sandbox/agent-sessions@1", "config": {"agent": "codex", "list": "x"}}
                ]}},
                {"type": "com.docker.sandbox/acp@1", "config": {"command": ["no-agent"]}}
            ]
        });
        let agent = KitAgent::from_descriptor(&descriptor).unwrap();
        let acp = agent.acp.unwrap();
        assert_eq!(acp.command, ["/bin/sh", "-c", "codex-acp --x"]);
        assert_eq!(acp.env["A"], "1");
        assert_eq!(acp.protocol_version, Some(1));
        assert_eq!(
            agent.sessions,
            Some(serde_json::json!({"agent": "codex", "list": "x"}))
        );
        assert_eq!(
            KitAgent::from_descriptor(&serde_json::json!({})).unwrap(),
            KitAgent::default()
        );
    }

    #[test]
    fn session_verbs_belong_to_the_selected_adapter_and_metadata_is_bounded() {
        let adapter = |agent: &str| serde_json::json!({"type": "com.docker.sandbox/acp@1", "config": {"agent": agent, "command": ["a"]}});
        let sessions = serde_json::json!({"type": "com.docker.sandbox/agent-sessions@1", "config": {"list": "x"}});
        // One adapter: its Kit's only sessions declaration is its own.
        let one = serde_json::json!({"capabilities": [adapter("a"), sessions]});
        assert!(KitAgent::from_descriptor(&one).unwrap().sessions.is_some());
        // Credential services, sorted and once each, from groups too.
        let credential = |service: &str| serde_json::json!({"type": "com.docker.sandbox/credential@1", "config": {"service": service}});
        let services = serde_json::json!({"capabilities": [
            credential("openai"), {"group": {"capabilities": [credential("anthropic"), credential("openai")]}}
        ]});
        assert_eq!(
            KitAgent::from_descriptor(&services).unwrap().services,
            ["anthropic", "openai"]
        );
        // marsh's model option joins the session verbs as `model`.
        let model = |args: serde_json::Value| {
            serde_json::json!({"capabilities": [
                {"type": "com.docker.sandbox/agent-sessions@1", "config": {"prompt": ["-p", "{{.Prompt}}"]}},
                {"type": AGENT_MODEL_CAPABILITY, "config": {"args": args}}
            ]})
        };
        let agent = KitAgent::from_descriptor(&model(serde_json::json!(["--model", "{{.Model}}"])))
            .unwrap();
        assert_eq!(
            agent.sessions.unwrap()["model"],
            serde_json::json!(["--model", "{{.Model}}"])
        );
        assert!(KitAgent::from_descriptor(&model(serde_json::json!(["--model"]))).is_err());
        // `services: ["*"]` declares a multi-provider agent.
        let multi = |services: serde_json::Value| {
            serde_json::json!({"capabilities": [credential("anthropic"),
                {"type": AGENT_MODEL_CAPABILITY, "config": {"args": ["--model", "{{.Model}}"], "services": services}}]})
        };
        assert_eq!(
            KitAgent::from_descriptor(&multi(serde_json::json!(["*"])))
                .unwrap()
                .services,
            ["*", "anthropic"]
        );
        assert!(KitAgent::from_descriptor(&multi(serde_json::json!(["openai"]))).is_err());
        // A key counts only on a host the Kit both allows and injects it for.
        let injecting = |service: &str, domain: &str| {
            serde_json::json!({
                "type": "com.docker.sandbox/credential@1",
                "config": {"service": service, "apiKey": {"inject": [{"domain": domain, "header": "Authorization", "format": "Bearer %s"}]}}
            })
        };
        let reach = KitAgent::from_descriptor(&serde_json::json!({"capabilities": [
            {"type": "com.docker.sandbox/network-policy@1",
             "config": {"runtime": {"allow": ["api.openai.com:443", "api.x.ai:443"]}}},
            injecting("openai", "api.openai.com"),
            injecting("mistral", "api.mistral.ai"),
            {"group": {"capabilities": [injecting("xai", "api.openai.com")]}},
        ]}))
        .unwrap();
        assert_eq!(
            reach.reaches,
            BTreeMap::from([
                ("openai".to_owned(), vec!["api.openai.com".to_owned()]),
                ("xai".to_owned(), vec!["api.openai.com".to_owned()]),
            ])
        );
        // Two adapters and an unnamed declaration: whose it is is unknown.
        let two = serde_json::json!({"capabilities": [adapter("a"), adapter("b"), sessions]});
        assert!(KitAgent::from_descriptor(&two).unwrap().sessions.is_none());
        let bad = |config: serde_json::Value, kind: &str| {
            KitAgent::from_descriptor(
                &serde_json::json!({"capabilities": [{"type": kind, "config": config}]}),
            )
        };
        let acp = "com.docker.sandbox/acp@1";
        for env in [
            serde_json::json!({"PATH": "/x"}),
            serde_json::json!({"MARSH_JOB": "x"}),
            serde_json::json!({"BAD NAME": "x"}),
            serde_json::json!({"BIG": "x".repeat(1 << 20)}),
        ] {
            assert!(
                bad(
                    serde_json::json!({"agent": "a", "command": ["a"], "env": env}),
                    acp
                )
                .is_err()
            );
        }
        let many = (0..300)
            .map(|index| (format!("V{index}"), serde_json::json!("x")))
            .collect::<serde_json::Map<_, _>>();
        assert!(
            bad(
                serde_json::json!({"agent": "a", "command": ["a"], "env": many}),
                acp
            )
            .is_err()
        );
        assert!(
            bad(
                serde_json::json!({"list": "x".repeat(SESSIONS_BYTES)}),
                "com.docker.sandbox/agent-sessions@1"
            )
            .is_err()
        );
    }

    #[test]
    fn the_usage_option_joins_the_session_verbs() {
        let usage = |parser: &str| {
            serde_json::json!({"capabilities": [
                {"type": "com.docker.sandbox/agent-sessions@1", "config": {"prompt": ["-p", "{{.Prompt}}"]}},
                {"type": crate::usage::AGENT_USAGE_CAPABILITY,
                 "config": {"args": ["--output-format", "json"], "parser": parser}}
            ]})
        };
        assert_eq!(
            KitAgent::from_descriptor(&usage("claude-json"))
                .unwrap()
                .sessions
                .unwrap()["usage"],
            serde_json::json!({"args": ["--output-format", "json"], "parser": "claude-json"})
        );
        // A bad one fails closed.
        assert!(KitAgent::from_descriptor(&usage("guess")).is_err());
    }

    #[test]
    fn docker_inference_capability_is_parsed() {
        let descriptor = serde_json::json!({"capabilities": [
            {"type": DOCKER_INFERENCE_CAPABILITY, "optional": true}
        ]});
        let agent = KitAgent::from_descriptor(&descriptor).unwrap();
        assert!(agent.docker_inference);
        assert_eq!(agent.services, Vec::<String>::new());
        assert_eq!(agent.reaches, BTreeMap::new());
    }
}
