#!/usr/bin/env node
// Build a per-job Codex model catalog JSON for Docker Inference
// (`https://inference.docker.com/v1`) from Codex's own bundled model metadata
// and Docker's reviewed prompts, without mutating ~/.codex/config.toml.
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";

const [codexBin, outPath, requestedModel = "", probeOnly = "0"] = process.argv.slice(2);
const gatewayHost = "inference.docker.com";
const promptsPath = "/opt/marsh/codex/docker-managed-prompts.json";

const bundledManaged = [
  {
    id: "deepseek-ai/deepseek-v4.1-flash-1017",
    name: "DeepSeek V4.1 Flash",
    input: ["text", "image"],
    context: 1048576,
    reasoning: ["low", "high", "max"],
  },
  {
    id: "moonshotai/kimi-k3.1-pro",
    name: "Kimi K3.1 Pro",
    input: ["text", "image"],
    context: 1048576,
    reasoning: [],
  },
  {
    id: "zai-org/glm-5.3",
    name: "GLM 5.3",
    input: ["text"],
    context: 1048576,
    reasoning: ["low", "high", "max"],
  },
  {
    id: "zai-org/glm-5.3-flash",
    name: "GLM 5.3 Flash",
    input: ["text", "image"],
    context: 1048576,
    reasoning: ["low", "high", "max"],
  },
];

async function probeGateway() {
  if (!process.env.HTTPS_PROXY) return null;
  try {
    const res = await fetch(`https://${gatewayHost}/v1/models`, {
      headers: { Authorization: "Bearer proxy-managed" },
      signal: AbortSignal.timeout(2500),
    });
    if (!res.ok) return null;
    const body = await res.json();
    if (!Array.isArray(body?.data)) return null;
    const models = body.data.filter(
      (m) =>
        typeof m?.id === "string" &&
        m.id.length > 0 &&
        m.provider === "docker" &&
        Array.isArray(m.endpoints) &&
        m.endpoints.includes("/v1/responses"),
    );
    return models.length > 0 ? models : null;
  } catch {
    return null;
  }
}

async function main() {
  if (probeOnly === "1") {
    const live = await probeGateway();
    if (!live) process.exit(4);
  }

  let prompts = {};
  try {
    prompts = JSON.parse(readFileSync(promptsPath, "utf8"));
  } catch {
    prompts = {};
  }

  const raw = execFileSync(codexBin, ["debug", "models", "--bundled"], {
    encoding: "utf8",
    timeout: 15_000,
    maxBuffer: 16 * 1024 * 1024,
  });
  const parsed = JSON.parse(raw);
  const template = (parsed.models || []).find(
    (m) => m.visibility === "list" && m.use_responses_lite !== true && m.tool_mode == null,
  );
  if (!template) {
    console.error("codex kit: bundled model catalog lists no standard Responses models");
    process.exit(1);
  }

  const models = [...bundledManaged];
  if (requestedModel && !models.some((m) => m.id === requestedModel)) {
    models.unshift({
      id: requestedModel,
      name: requestedModel,
      input: ["text", "image"],
      context: 1048576,
      reasoning: ["low", "high", "max"],
    });
  }

  const fallbackPrompt =
    "Read the relevant project instructions and code. Keep requested edits focused, preserve unrelated work, and report which checks ran and which did not.";

  const catalog = {
    models: models.map((model, index) => ({
      slug: model.id,
      display_name: model.name,
      description: "Available through Docker Inference",
      visibility: "list",
      supported_in_api: true,
      priority: index + 1,
      base_instructions: `The currently selected model is ${model.name}.\n\n${
        prompts[model.id] || fallbackPrompt
      }`,
      shell_type: template.shell_type,
      truncation_policy: template.truncation_policy,
      effective_context_window_percent: template.effective_context_window_percent,
      context_window: model.context,
      max_context_window: model.context,
      input_modalities: model.input,
      default_reasoning_level: model.reasoning.includes("high") ? "high" : null,
      supported_reasoning_levels: model.reasoning.map((effort) => ({
        effort,
        description: `${effort} reasoning effort`,
      })),
      supports_reasoning_summary_parameter: false,
      default_reasoning_summary: "none",
      support_verbosity: false,
      default_verbosity: null,
      apply_patch_tool_type: null,
      experimental_supported_tools: [],
      supports_search_tool: false,
      use_responses_lite: false,
      additional_speed_tiers: [],
      service_tiers: [],
      availability_nux: null,
      upgrade: null,
    })),
  };

  writeFileSync(outPath, `${JSON.stringify(catalog, null, 2)}\n`, {
    encoding: "utf8",
    mode: 0o600,
  });
}

main().catch((error) => {
  console.error(`codex kit: docker inference catalog failed: ${error.message}`);
  process.exit(1);
});
