#!/bin/sh
set -eu
# marsh updates this Kit's image itself (`marsh status` shows when). Upstream's
# `hermes update` has nothing to update in a container, and its refusal tells
# you to `docker pull` an image marsh does not use.
if [ "${1-}" = update ]; then
  echo 'hermes: update is handled by marsh, which keeps this Kit current on its own; `hermes --version` shows the installed release, and `marsh status` the last update' >&2
  exit 125
fi
# marsh names the home; Hermes keeps its state in ~/.hermes there.
export HOME="${MARSH_SELECTED_HOME:-$HOME}"
mkdir -p "$HOME/.hermes" "$HOME/.agents/skills"
# Each marsh job is a fresh container: a gateway socket left in the shared home
# belongs to an earlier, finished job, and Hermes would refuse it as unsafe.
rm -f "$HOME/.hermes/gateway.sock" "$HOME/.hermes/gateway.sock.path" "$HOME"/.hermes/state/*.sock
# SBX replaces these placeholders with your real key at the provider's API.
provider=
if [ "${SBX_CRED_GOOGLE_MODE:-none}" != none ]; then
  export GEMINI_API_KEY=proxy-managed; provider=gemini
fi
if [ "${SBX_CRED_ANTHROPIC_MODE:-none}" != none ]; then
  export ANTHROPIC_API_KEY=proxy-managed; provider=anthropic
fi
case "${SBX_CRED_GITHUB_MODE:-none}" in
  apikey) [ -n "${GH_TOKEN:-}" ] || [ -n "${GITHUB_TOKEN:-}" ] || export GH_TOKEN=proxy-managed ;;
esac
# First run: start from the defaults, using the provider of a key SBX manages.
# Afterwards the config is yours.
config="$HOME/.hermes/config.yaml"
first_run=0
if [ ! -e "$config" ]; then
  first_run=1
  if [ -n "$provider" ]; then
    printf 'model:\n  provider: %s\n\n' "$provider" > "$config"
  fi
  cat /opt/hermes/defaults/config.yaml >> "$config"
fi
# Docker Inference (`inference.docker.com` via `sbx login`): register the
# `docker-managed` provider, and select it as default on first run when no
# BYOK provider key is bound.
if [ "${DOCKER_INFERENCE_TOKEN:-}" = proxy-managed ]; then
  select_docker_default=0
  if [ "$first_run" = 1 ] && [ -z "$provider" ]; then
    select_docker_default=1
  fi
  /opt/hermes/src/.venv/bin/python /opt/hermes/defaults/docker_inference.py \
    "$config" "$select_docker_default" ||
    echo 'hermes kit: could not configure Docker Inference in config.yaml' >&2
fi
# The sandbox's MCP gateway (your work tools): keep an `mcp-gateway` entry
# pointing at it. The bearer is SBX's sentinel name; SBX swaps in the real
# credential. A customized entry of that name is left alone.
if [ "${MCP_GATEWAY_URL:-}" = http://mcp-gateway.docker.internal/mcp ] &&
   printf '%s' "${MCP_SENTINEL_TOKEN_NAME:-}" | grep -Eq '^[A-Za-z0-9._-]{1,128}$'; then
  /opt/hermes/src/.venv/bin/python /opt/hermes/defaults/gateway.py "$config" ||
    echo 'hermes kit: could not add the MCP gateway to config.yaml' >&2
fi
# Per-run instructions: marsh's job context, and the shared-skills rule.
rule='You run in a marsh sandbox that marsh keeps up to date. `hermes --version` shows your installed release; do not run `hermes update`, which does not apply here.
Skills you create go to the shared folder that every agent in this marsh home reads. Create them flat, with no category.
To use other agents or models (a second opinion, parallel work, a different vendor), start them as marsh child jobs as described above, e.g. codex exec, claude -p, pi -p, with fanout or split; do not simulate them yourself.'
if [ -r /run/marsh/context.md ]; then
  HERMES_EPHEMERAL_SYSTEM_PROMPT="$(cat /run/marsh/context.md)

$rule"
else
  HERMES_EPHEMERAL_SYSTEM_PROMPT=$rule
fi
export HERMES_EPHEMERAL_SYSTEM_PROMPT
# The job container is the sandbox boundary, as for the claude, codex and pi
# Kits, so Hermes's own command-approval prompts are off. Hermes still blocks
# its hardline commands and honors approvals.deny rules. To get the prompts
# back, `export HERMES_YOLO_MODE=0` before running hermes.
export HERMES_YOLO_MODE="${HERMES_YOLO_MODE:-1}"
exec /opt/hermes/src/.venv/bin/hermes "$@"
