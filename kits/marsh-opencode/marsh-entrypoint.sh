#!/bin/sh
set -eu
umask 077

# A fresh job must run the Kit's pinned executable.
export OPENCODE_DISABLE_AUTOUPDATE=1
case "${1:-}" in
  update|upgrade)
    echo 'opencode kit: OpenCode is pinned by the Kit image; self-updates are disabled.' >&2
    echo 'Upgrade marsh on the Mac, or register a rebuilt OpenCode Kit. See https://runmar.sh/docs/kits.html#updating-agent-versions' >&2
    exit 125 ;;
esac

selected=${MARSH_SELECTED_HOME:-${HOME:-/home/agent}}
case "$selected" in
  /*) ;;
  *) echo "opencode kit: MARSH_SELECTED_HOME must be absolute" >&2; exit 125 ;;
esac
export HOME=$selected
mkdir -p "$HOME/.config/opencode" "$HOME/.agents/skills"

# OpenCode enables a provider only when an API-key-shaped value is in the job
# environment. The host never passes the real key: this fixed sentinel is
# replaced by stock SBX's credential proxy on the allowed provider endpoint.
case "${SBX_CRED_ANTHROPIC_MODE:-none}" in
  apikey) export ANTHROPIC_API_KEY=proxy-managed ;;
esac
case "${SBX_CRED_OPENAI_MODE:-none}" in
  apikey) export OPENAI_API_KEY=proxy-managed ;;
esac
case "${SBX_CRED_GOOGLE_MODE:-none}" in
  apikey) export GEMINI_API_KEY=proxy-managed ;;
esac
case "${SBX_CRED_MISTRAL_MODE:-none}" in
  apikey) export MISTRAL_API_KEY=proxy-managed ;;
esac
case "${SBX_CRED_XAI_MODE:-none}" in
  apikey) export XAI_API_KEY=proxy-managed ;;
esac
case "${SBX_CRED_OPENROUTER_MODE:-none}" in
  apikey) export OPENROUTER_API_KEY=proxy-managed ;;
esac
case "${SBX_CRED_GITHUB_MODE:-none}" in
  apikey) [ -n "${GH_TOKEN:-}" ] || [ -n "${GITHUB_TOKEN:-}" ] || export GH_TOKEN=proxy-managed ;;
esac

task_mcp=0
if /run/marsh/bin/marsh task-mcp --help >/dev/null 2>&1; then
  task_mcp=1
fi

acp_mode=0
if [ "${1:-}" = --acp ]; then
  acp_mode=1
fi

# Merge runtime OpenCode settings into OPENCODE_CONFIG_CONTENT without writing
# to the selected home or project:
# - autoupdate: false (Kit pins the binary)
# - permission: allow all tools in the job container, denying built-in subagent
#   (`task`) when marsh's task tool is active so delegation goes through marsh
# - instructions: include /run/marsh/context.md when present
# - mcp.marsh: register marsh task-mcp when active
# - mcp.mcp-gateway (CLI mode): register stock SBX's MCP Gateway when configured
#   (ACP mode passes mcp-gateway on session/new via mcp-gateway-proxy.mjs)
OPENCODE_CONFIG_CONTENT=$(node - "$task_mcp" "$acp_mode" \
  "${MCP_GATEWAY_URL:-}" "${MCP_SENTINEL_TOKEN_NAME:-}" <<'NODE'
const fs = require("node:fs");
const [taskFlag, acpFlag, mcpUrl, mcpToken] = process.argv.slice(2);
const hasTask = taskFlag === "1";
const isAcp = acpFlag === "1";

let config = {};
if (process.env.OPENCODE_CONFIG_CONTENT) {
  config = JSON.parse(process.env.OPENCODE_CONFIG_CONTENT);
  if (config === null || Array.isArray(config) || typeof config !== "object") {
    throw new Error("opencode kit: OPENCODE_CONFIG_CONTENT must be a JSON object");
  }
}

config.autoupdate = false;

let permission = {};
if (config.permission === "allow" || config.permission === "ask" || config.permission === "deny") {
  permission["*"] = config.permission;
} else if (config.permission !== null && typeof config.permission === "object" && !Array.isArray(config.permission)) {
  permission = { ...config.permission };
}
if (permission["*"] === undefined) {
  permission["*"] = "allow";
}
if (hasTask && permission.task === undefined) {
  permission.task = "deny";
}
config.permission = permission;

if (fs.existsSync("/run/marsh/context.md")) {
  const existing = Array.isArray(config.instructions) ? config.instructions : [];
  config.instructions = existing.includes("/run/marsh/context.md")
    ? existing
    : [...existing, "/run/marsh/context.md"];
}

const mcp = config.mcp !== null && typeof config.mcp === "object" && !Array.isArray(config.mcp)
  ? { ...config.mcp }
  : {};
if (hasTask) {
  mcp.marsh = { type: "local", command: ["/run/marsh/bin/marsh", "task-mcp"] };
}
if (!isAcp && mcpUrl && mcpToken) {
  mcp["mcp-gateway"] = {
    type: "remote",
    url: mcpUrl,
    headers: { Authorization: `Bearer ${mcpToken}` },
  };
}
if (Object.keys(mcp).length > 0) {
  config.mcp = mcp;
}

process.stdout.write(JSON.stringify(config));
NODE
)
export OPENCODE_CONFIG_CONTENT

if [ "$acp_mode" = 1 ]; then
  shift
  acp_auth_mode=none
  for cred_mode in \
    "${SBX_CRED_ANTHROPIC_MODE:-none}" \
    "${SBX_CRED_OPENAI_MODE:-none}" \
    "${SBX_CRED_GOOGLE_MODE:-none}" \
    "${SBX_CRED_MISTRAL_MODE:-none}" \
    "${SBX_CRED_XAI_MODE:-none}" \
    "${SBX_CRED_OPENROUTER_MODE:-none}"; do
    if [ "$cred_mode" != none ]; then
      acp_auth_mode=$cred_mode
      break
    fi
  done
  if [ "$acp_auth_mode" = none ] && {
    [ -n "${ANTHROPIC_API_KEY:-}" ] || [ -n "${ANTHROPIC_AUTH_TOKEN:-}" ] ||
    [ -n "${ANTHROPIC_BASE_URL:-}" ] || [ -n "${OPENAI_API_KEY:-}" ] ||
    [ -n "${OPENAI_BASE_URL:-}" ] || [ -n "${GEMINI_API_KEY:-}" ] ||
    [ -n "${MISTRAL_API_KEY:-}" ] || [ -n "${XAI_API_KEY:-}" ] ||
    [ -n "${OPENROUTER_API_KEY:-}" ];
  }; then
    acp_auth_mode=env
  fi
  printf 'marsh-auth-mode=%s\n' "$acp_auth_mode" >&2
  if [ "$task_mcp" = 1 ]; then
    export MARSH_TASK_MCP=reserve
  else
    unset MARSH_TASK_MCP || :
  fi
  exec node /opt/marsh/opencode/mcp-gateway-proxy.mjs /usr/local/bin/opencode acp "$@"
fi

exec /usr/local/bin/opencode "$@"
