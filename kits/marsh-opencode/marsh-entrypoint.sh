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
# - providers.docker-managed: register Docker Inference (`inference.docker.com`)
#   when SBX exposes DOCKER_INFERENCE_TOKEN=proxy-managed; default to it only
#   when no BYOK provider or explicit user model is configured
# - mcp.marsh: register marsh task-mcp when active
# - mcp.mcp-gateway (CLI mode): register stock SBX's MCP Gateway when configured
#   (ACP mode passes mcp-gateway on session/new via mcp-gateway-proxy.mjs)
has_byok=0
for cred_mode in \
  "${SBX_CRED_ANTHROPIC_MODE:-none}" \
  "${SBX_CRED_OPENAI_MODE:-none}" \
  "${SBX_CRED_GOOGLE_MODE:-none}" \
  "${SBX_CRED_MISTRAL_MODE:-none}" \
  "${SBX_CRED_XAI_MODE:-none}" \
  "${SBX_CRED_OPENROUTER_MODE:-none}"; do
  if [ "$cred_mode" != none ]; then
    has_byok=1
    break
  fi
done
if [ "$has_byok" = 0 ] && {
  [ -n "${ANTHROPIC_API_KEY:-}" ] || [ -n "${ANTHROPIC_AUTH_TOKEN:-}" ] ||
  [ -n "${ANTHROPIC_BASE_URL:-}" ] || [ -n "${OPENAI_API_KEY:-}" ] ||
  [ -n "${OPENAI_BASE_URL:-}" ] || [ -n "${GEMINI_API_KEY:-}" ] ||
  [ -n "${MISTRAL_API_KEY:-}" ] || [ -n "${XAI_API_KEY:-}" ] ||
  [ -n "${OPENROUTER_API_KEY:-}" ];
}; then
  has_byok=1
fi

OPENCODE_CONFIG_CONTENT=$(node - "$task_mcp" "$acp_mode" \
  "${MCP_GATEWAY_URL:-}" "${MCP_SENTINEL_TOKEN_NAME:-}" \
  "${DOCKER_INFERENCE_TOKEN:-}" "$has_byok" \
  "${XDG_CONFIG_HOME:-$HOME/.config}/opencode" \
  "${XDG_DATA_HOME:-$HOME/.local/share}/opencode" <<'NODE'
const fs = require("node:fs");
const nodePath = require("node:path");
const [taskFlag, acpFlag, mcpUrl, mcpToken, inferenceToken, byokFlag, configDir, dataDir] = process.argv.slice(2);
const hasTask = taskFlag === "1";
const isAcp = acpFlag === "1";
const hasInference = inferenceToken === "proxy-managed";
const hasByok = byokFlag === "1";

const readRegular = (file) => {
  let fd;
  try {
    fd = fs.openSync(file, fs.constants.O_RDONLY | fs.constants.O_NONBLOCK);
    const stat = fs.fstatSync(fd);
    if (!stat.isFile() || stat.size > 4 << 20) return undefined;
    const buffer = Buffer.alloc(stat.size);
    return buffer.subarray(0, fs.readSync(fd, buffer, 0, stat.size, 0)).toString("utf8");
  } catch (_) {
    return undefined;
  } finally {
    if (fd !== undefined) fs.closeSync(fd);
  }
};

const hasSavedAuthOrModel = () => {
  const authText = readRegular(nodePath.join(dataDir, "auth.json"));
  if (authText) {
    try {
      const auth = JSON.parse(authText);
      if (auth && typeof auth === "object" && !Array.isArray(auth) && Object.keys(auth).length > 0) {
        return true;
      }
    } catch (_) {}
  }
  const candidates = [
    nodePath.join(configDir, "opencode.json"),
    nodePath.join(configDir, "opencode.jsonc"),
    "opencode.json",
    "opencode.jsonc",
    ...(process.env.OPENCODE_CONFIG ? [process.env.OPENCODE_CONFIG] : []),
  ];
  for (const file of candidates) {
    const text = readRegular(file);
    if (!text) continue;
    try {
      const parsed = JSON.parse(text);
      if (parsed && typeof parsed === "object" && typeof parsed.model === "string" && parsed.model.length > 0) {
        return true;
      }
    } catch (_) {
      // JSONC or custom config naming `"model"` conservatively keeps user control.
      if (new RegExp('"model"\\s*:\\s*"[^\\x22]+"').test(text)) return true;
    }
  }
  return false;
};

async function inferenceAvailable() {
  if (!process.env.HTTPS_PROXY) return false;
  try {
    const res = await fetch("https://inference.docker.com/v1/models", {
      headers: { Authorization: "Bearer proxy-managed" },
      signal: AbortSignal.timeout(2500),
    });
    if (!res.ok) return false;
    const body = await res.json();
    return Array.isArray(body?.data) && body.data.some(m => m?.provider === "docker");
  } catch (_) {
    return false;
  }
}

(async () => {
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

  if (hasInference) {
    const providers = config.providers !== null && typeof config.providers === "object" && !Array.isArray(config.providers)
      ? { ...config.providers }
      : {};
    if (providers["docker-managed"] === undefined) {
      const model = (name, input, effort, cost) => ({
        name,
        cost,
        limit: { context: 1048576, output: 262144 },
        capabilities: {
          tools: true,
          input,
          output: ["text"],
          reasoning: { supported: true, effort },
        },
      });
      providers["docker-managed"] = {
        name: "Docker Inference",
        package: "aisdk:@ai-sdk/openai-compatible",
        settings: {
          baseURL: "https://inference.docker.com/v1",
          apiKey: "proxy-managed",
        },
        // Inference uses its own pool, independent of the hosted MCP transport.
        headers: { Connection: "close" },
        models: {
          "deepseek-ai/deepseek-v4.1-flash-1017": model(
            "DeepSeek V4.1 Flash",
            ["text", "image"],
            ["none", "low", "high", "max"],
            { input: 0.30, output: 1.20, cache: { read: 0.007, write: 0.30 } },
          ),
          "moonshotai/kimi-k3.1-pro": model(
            "Kimi K3.1 Pro",
            ["text", "image"],
            ["none", "low", "high", "max"],
            { input: 2.00, output: 10.00, cache: { read: 0.20, write: 2.00 } },
          ),
          "zai-org/glm-5.3": model(
            "GLM 5.3",
            ["text"],
            ["low", "high", "max"],
            { input: 1.40, output: 4.40, cache: { read: 0.14, write: 1.40 } },
          ),
          "zai-org/glm-5.3-flash": model(
            "GLM 5.3 Flash",
            ["text", "image"],
            ["low", "high", "max"],
            { input: 0.15, output: 0.50, cache: { read: 0.03, write: 0.15 } },
          ),
        },
      };
    }
    config.providers = providers;

    if (!hasByok && config.model === undefined && !hasSavedAuthOrModel() && await inferenceAvailable()) {
      config.model = "docker-managed/deepseek-ai/deepseek-v4.1-flash-1017";
      if (config.small_model === undefined) {
        config.small_model = "docker-managed/zai-org/glm-5.3-flash";
      }
    }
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
})();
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
  elif [ "$acp_auth_mode" = none ] && [ "${DOCKER_INFERENCE_TOKEN:-}" = proxy-managed ]; then
    acp_auth_mode=docker-inference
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
