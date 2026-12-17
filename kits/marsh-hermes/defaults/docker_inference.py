"""Register Docker Inference (`providers.docker-managed`) in Hermes config.yaml.

Run by the Kit's entrypoint when SBX exposes `DOCKER_INFERENCE_TOKEN=proxy-managed`.
Preserves existing user providers and settings, and selects `custom:docker-managed`
as the default model only when requested (first run with no BYOK provider bound).
"""
import json
import os
import sys
import urllib.request

sys.path.insert(0, "/opt/hermes/src")
from ruamel.yaml import YAML  # noqa: E402
from utils import atomic_roundtrip_yaml_update  # noqa: E402


def gateway_available() -> bool:
    if not os.environ.get("HTTPS_PROXY"):
        return False
    req = urllib.request.Request(
        f"{ORIGIN}/models",
        headers={"Authorization": "Bearer proxy-managed"},
    )
    try:
        with urllib.request.urlopen(req, timeout=2.5) as resp:
            if resp.status != 200:
                return False
            data = json.loads(resp.read(1 << 20))
            return isinstance(data.get("data"), list) and any(
                isinstance(m, dict) and m.get("provider") == "docker"
                for m in data["data"]
            )
    except Exception:
        return False

ORIGIN = "https://inference.docker.com/v1"
DEFAULT_MODEL = "deepseek-ai/deepseek-v4.1-flash-1017"
MODELS = {
    "deepseek-ai/deepseek-v4.1-flash-1017": {
        "context_length": 1048576,
        "reasoning_efforts": ["none", "low", "high", "max"],
    },
    "moonshotai/kimi-k3.1-pro": {
        "context_length": 1048576,
        "reasoning_efforts": ["none", "low", "high", "max"],
    },
    "zai-org/glm-5.3": {
        "context_length": 1048576,
        "reasoning_efforts": ["low", "high", "max"],
    },
    "zai-org/glm-5.3-flash": {
        "context_length": 1048576,
        "reasoning_efforts": ["low", "high", "max"],
    },
}

PROVIDER = {
    "name": "Docker Inference",
    "api": ORIGIN,
    "api_key": "proxy-managed",
    "transport": "openai_chat",
    "extra_headers": {"X-Infgw-Client": "hermes"},
    "session_affinity_header": "x-infgw-session-id",
    "default_model": DEFAULT_MODEL,
    "discover_models": False,
    "models": MODELS,
}

path = sys.argv[1]
select_default = len(sys.argv) > 2 and sys.argv[2] == "1"

if os.path.islink(path):
    sys.exit(0)

with open(path) as handle:
    config = YAML(typ="safe").load(handle) or {}

current = (config.get("providers") or {}).get("docker-managed")
ours = current is None or (
    isinstance(current, dict)
    and current.get("api") == ORIGIN
    and current.get("api_key") == "proxy-managed"
)
if ours and current != PROVIDER:
    atomic_roundtrip_yaml_update(path, "providers.docker-managed", PROVIDER)

if select_default and gateway_available():
    model = config.get("model") or {}
    if isinstance(model, str):
        model = {"default": model}
    if isinstance(model, dict) and not model.get("provider"):
        updated = {
            **model,
            "provider": "custom:docker-managed",
            "default": DEFAULT_MODEL,
            "base_url": ORIGIN,
            "api_mode": "chat_completions",
            "context_length": MODELS[DEFAULT_MODEL]["context_length"],
        }
        atomic_roundtrip_yaml_update(path, "model", updated)
