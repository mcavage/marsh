#!/bin/sh
# ACP mode of the codex Kit (its acp@1 adapter, `--acp`) runs the official
# codex-acp adapter on stdio.
set -eu
umask 077
temporary=
trap 'test -z "$temporary" || rm -f "$temporary"' EXIT

selected=${MARSH_SELECTED_HOME:-${HOME:-/home/agent}}
case "$selected" in
  /*) HOME=$selected; export HOME ;;
  *) echo "codex kit (ACP): MARSH_SELECTED_HOME must be absolute" >&2; exit 125 ;;
esac
# ACP sessions keep their own Codex home, separate from the CLI's .codex.
CODEX_HOME="$HOME/.codex-acp"
export CODEX_HOME
# The adapter must never try to open a login browser.
NO_BROWSER=1
export NO_BROWSER
mkdir -p "$CODEX_HOME"
# The selected home is a host mount; Codex app-server's SQLite runtime needs
# native Linux filesystem semantics. Its session files still use CODEX_HOME.
CODEX_SQLITE_HOME=$(mktemp -d /tmp/marsh-codex-sqlite.XXXXXX)
export CODEX_SQLITE_HOME

mode=${SBX_CRED_OPENAI_MODE:-none}
codex_inference_catalog=
acp_auth_mode=$mode
if [ "$acp_auth_mode" = none ] && { [ -n "${OPENAI_API_KEY:-}" ] || [ -n "${OPENAI_BASE_URL:-}" ]; }; then
  acp_auth_mode=env
elif [ "$acp_auth_mode" = none ] &&
     [ "${DOCKER_INFERENCE_TOKEN:-}" = proxy-managed ] &&
     [ -n "${HTTPS_PROXY:-}" ]; then
  acp_has_own=0
  if [ -f "$CODEX_HOME/auth.json" ] &&
     ! grep -Eq '^[[:space:]]*\{[[:space:]]*"OPENAI_API_KEY"[[:space:]]*:[[:space:]]*"proxy-managed"[[:space:]]*\}[[:space:]]*$' "$CODEX_HOME/auth.json"; then
    acp_has_own=1
  fi
  if [ -f "$CODEX_HOME/config.toml" ] &&
     grep -Eq '^[[:space:]]*model_provider[[:space:]]*=' "$CODEX_HOME/config.toml" &&
     ! grep -Eq '^[[:space:]]*model_provider[[:space:]]*=[[:space:]]*"sandboxd"' "$CODEX_HOME/config.toml"; then
    acp_has_own=1
  fi
  if [ "$acp_has_own" = 0 ]; then
    codex_inference_dir=$(mktemp -d /tmp/marsh-codex-inference.XXXXXX)
    codex_inference_catalog="$codex_inference_dir/models.json"
    if node /opt/marsh/codex/docker-inference-catalog.mjs \
        /opt/marsh/codex-acp/node_modules/.bin/codex \
        "$codex_inference_catalog" "" 1; then
      acp_auth_mode=docker-inference
    else
      rm -rf "$codex_inference_dir"
      codex_inference_catalog=
    fi
  fi
fi
printf 'marsh-auth-mode=%s\n' "$acp_auth_mode" >&2
config="$CODEX_HOME/config.toml"
if [ ! -e "$config" ] && [ ! -L "$config" ]; then
  project=$(node -p 'JSON.stringify(process.cwd())')
  temporary=$(mktemp "$CODEX_HOME/.config.XXXXXX")
  {
    printf 'approval_policy = "never"\nsandbox_mode = "danger-full-access"\n'
    case "$mode" in
      oauth)
        printf 'model_provider = "sandboxd"\n\n[model_providers.sandboxd]\n'
        printf 'name = "Sandbox Proxy"\nbase_url = "https://chatgpt.com/backend-api/codex"\n'
        printf 'experimental_bearer_token = "oai-oat01-proxy-managed"\nrequires_openai_auth = false\n'
        ;;
    esac
    printf '\n[projects.%s]\ntrust_level = "trusted"\n' "$project"
  } > "$temporary"
  if ! ln "$temporary" "$config" 2>/dev/null && [ ! -f "$config" ]; then
    echo "codex kit (ACP): atomic config creation failed" >&2
    exit 125
  fi
  rm -f "$temporary"
fi
if [ -L "$config" ] || [ ! -f "$config" ]; then
  echo "codex kit (ACP): config.toml must be a regular file" >&2
  exit 125
fi
if grep -Eq '^[[:space:]]*sqlite_home[[:space:]]*=' "$config"; then
  echo "codex kit (ACP): sqlite_home override can place SQLite on the host mount" >&2
  exit 125
fi
case "$mode" in
  apikey) export OPENAI_API_KEY=proxy-managed ;;
esac
case "${SBX_CRED_GITHUB_MODE:-none}" in
  apikey) [ -n "${GH_TOKEN:-}" ] || [ -n "${GITHUB_TOKEN:-}" ] || export GH_TOKEN=proxy-managed ;;
esac
case "$mode" in
  apikey|oauth)
    if [ ! -e "$CODEX_HOME/auth.json" ] && [ ! -L "$CODEX_HOME/auth.json" ]; then
      temporary=$(mktemp "$CODEX_HOME/.auth.XXXXXX")
      printf '%s\n' '{"OPENAI_API_KEY":"proxy-managed"}' > "$temporary"
      if ! ln "$temporary" "$CODEX_HOME/auth.json" 2>/dev/null &&
         [ ! -f "$CODEX_HOME/auth.json" ]; then
        echo "codex kit (ACP): atomic auth creation failed" >&2
        exit 125
      fi
      rm -f "$temporary"
    fi
    ;;
esac
if [ -L "$CODEX_HOME/auth.json" ] ||
   { [ -e "$CODEX_HOME/auth.json" ] && [ ! -f "$CODEX_HOME/auth.json" ]; }; then
  echo "codex kit (ACP): auth.json must be a regular file" >&2
  exit 125
fi

# The job container is the sandbox boundary, and Codex's bubblewrap sandbox
# cannot create namespaces in it. codex-acp ignores config.toml's
# sandbox_mode/approval_policy and starts every session in its "agent" mode
# (workspace-write, on-request), so start in its full-access mode (never,
# danger-full-access) unless the caller chose an initial mode. The ACP client
# can still switch modes per session.
INITIAL_AGENT_MODE=${INITIAL_AGENT_MODE:-agent-full-access}
export INITIAL_AGENT_MODE

# In an marsh job, /run/marsh/context.md (how to start child jobs) becomes the
# sessions' developer instructions through codex-acp's CODEX_CONFIG (merged
# into a caller's CODEX_CONFIG object); nothing is written to CODEX_HOME.
# When falling back to Docker Inference, also inject the managed provider into
# CODEX_CONFIG ephemerally.
if [ -r /run/marsh/context.md ] || [ -n "$codex_inference_catalog" ]; then
  CODEX_CONFIG=$(node -e '
const fs = require("fs");
let config = {};
if (process.env.CODEX_CONFIG) {
  config = JSON.parse(process.env.CODEX_CONFIG);
  if (config === null || Array.isArray(config) || typeof config !== "object") {
    throw new Error("codex kit (ACP): CODEX_CONFIG must be a JSON object");
  }
}
const contextPath = process.argv[1];
if (contextPath && fs.existsSync(contextPath) && config.developer_instructions === undefined) {
  config.developer_instructions = fs.readFileSync(contextPath, "utf8");
}
const inferenceCatalog = process.argv[3];
if (inferenceCatalog) {
  if (config.model === undefined) config.model = "deepseek-ai/deepseek-v4.1-flash-1017";
  config.model_provider = "docker-managed";
  config.model_catalog_json = inferenceCatalog;
  config.web_search = "disabled";
  config["model_providers.docker-managed.name"] = "Docker Inference";
  config["model_providers.docker-managed.base_url"] = "https://inference.docker.com/v1";
  config["model_providers.docker-managed.env_key"] = "DOCKER_INFERENCE_TOKEN";
  config["model_providers.docker-managed.wire_api"] = "responses";
  config["model_providers.docker-managed.requires_openai_auth"] = false;
  config["model_providers.docker-managed.supports_websockets"] = false;
}
// With the task tool (`marsh task-mcp`), subagents are marsh agents:
// Codex'"'"'s own multi-agent tools are off, and the task server (added to
// each session by mcp-gateway-proxy.mjs) gets the job'"'"'s wall time.
if (contextPath && fs.existsSync(contextPath) && process.argv[2] === "1") {
  const agents = config.agents !== null && typeof config.agents === "object" &&
    !Array.isArray(config.agents) ? config.agents : {};
  config.agents = {...agents, enabled: false};
  // V2 multi-agent (`features.multi_agent_v2`, e.g. in config.toml) ignores
  // `agents.enabled`: both features are off too.
  config["features.multi_agent"] = false;
  config["features.multi_agent_v2"] = false;
  // Codex 0.171 validates a server entry when it loads the config, before the
  // session adds its servers: the entry must name its transport, so it
  // carries the same command the proxy adds to each session.
  config["mcp_servers.marsh.command"] = "/run/marsh/bin/marsh";
  config["mcp_servers.marsh.args"] = ["task-mcp"];
  config["mcp_servers.marsh.tool_timeout_sec"] = 86400;
  // marsh'"'"'s own three task tools never ask for approval, whatever mode
  // the ACP client switches a session to; the proxy keeps the name `marsh`
  // for marsh'"'"'s own server.
  for (const tool of ["task", "task_output", "task_apply"]) {
    config[`mcp_servers.marsh.tools.${tool}.approval_mode`] = "approve";
  }
}
process.stdout.write(JSON.stringify(config));
' /run/marsh/context.md "$(/run/marsh/bin/marsh task-mcp --help >/dev/null 2>&1 && echo 1)" "$codex_inference_catalog")
  export CODEX_CONFIG
  # The session's MCP servers come from the ACP request, so the proxy adds
  # the task server there.
  if [ -r /run/marsh/context.md ] && /run/marsh/bin/marsh task-mcp --help >/dev/null 2>&1; then
    MARSH_TASK_MCP=add
    export MARSH_TASK_MCP
  fi
fi

exec node /opt/marsh/codex-acp/mcp-gateway-proxy.mjs /opt/marsh/codex-acp/node_modules/@agentclientprotocol/codex-acp/dist/index.js "$@"
