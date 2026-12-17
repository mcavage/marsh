// Docker Inference provider for Pi (`https://inference.docker.com/v1`).
// Registered for this session only via `pi.registerProvider`; nothing is
// written to ~/.pi/agent/models.json, so BYOK providers stay untouched.
// Stock SBX's host proxy replaces the placeholder `DOCKER_INFERENCE_TOKEN`
// bearer header with the user's `sbx login` token on `inference.docker.com`.
// Per-million-token rates match Docker Inference's published rate card.
const EFFORT_WITH_NONE = {
  off: "none",
  minimal: "low",
  low: "low",
  medium: "high",
  high: "high",
  xhigh: "max",
};

const EFFORT_NO_NONE = {
  off: null,
  minimal: "low",
  low: "low",
  medium: "high",
  high: "high",
  xhigh: "max",
};

const MODELS = [
  {
    id: "deepseek-ai/deepseek-v4.1-flash-1017",
    name: "DeepSeek V4.1 Flash",
    reasoning: true,
    thinkingLevelMap: EFFORT_WITH_NONE,
    input: ["text", "image"],
    cost: { input: 0.30, output: 1.20, cacheRead: 0.007, cacheWrite: 0.30 },
    contextWindow: 1048576,
    maxTokens: 262144,
  },
  {
    id: "moonshotai/kimi-k3.1-pro",
    name: "Kimi K3.1 Pro",
    reasoning: true,
    thinkingLevelMap: EFFORT_WITH_NONE,
    input: ["text", "image"],
    cost: { input: 2.00, output: 10.00, cacheRead: 0.20, cacheWrite: 2.00 },
    contextWindow: 1048576,
    maxTokens: 262144,
  },
  {
    id: "zai-org/glm-5.3",
    name: "GLM 5.3",
    reasoning: true,
    thinkingLevelMap: EFFORT_NO_NONE,
    input: ["text"],
    cost: { input: 1.40, output: 4.40, cacheRead: 0.14, cacheWrite: 1.40 },
    contextWindow: 1048576,
    maxTokens: 262144,
  },
  {
    id: "zai-org/glm-5.3-flash",
    name: "GLM 5.3 Flash",
    reasoning: true,
    thinkingLevelMap: EFFORT_NO_NONE,
    input: ["text", "image"],
    cost: { input: 0.15, output: 0.50, cacheRead: 0.03, cacheWrite: 0.15 },
    contextWindow: 1048576,
    maxTokens: 262144,
  },
];

export default function (pi) {
  if (process.env.DOCKER_INFERENCE_TOKEN !== "proxy-managed") return;
  if (typeof pi.registerProvider !== "function") return;
  pi.registerProvider("docker-managed", {
    name: "Docker Inference",
    baseUrl: "https://inference.docker.com/v1",
    apiKey: "DOCKER_INFERENCE_TOKEN",
    api: "openai-completions",
    authHeader: true,
    models: MODELS,
  });
}
