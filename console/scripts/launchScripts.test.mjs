import assert from "node:assert/strict";
import { buildClaudeScript, buildCodexScript } from "../src/lib/launchScripts.ts";

const claudeEnv = {
  ANTHROPIC_BASE_URL: "http://127.0.0.1:9999",
  ANTHROPIC_AUTH_TOKEN: "sk_test",
  ANTHROPIC_MODEL: "claude-sonnet-5",
  ANTHROPIC_DEFAULT_SONNET_MODEL: "claude-sonnet-5",
  ANTHROPIC_DEFAULT_OPUS_MODEL: "claude-opus-5",
  ANTHROPIC_DEFAULT_HAIKU_MODEL: "claude-haiku-4-5",
  ANTHROPIC_DEFAULT_FABLE_MODEL: "claude-fable-5",
  ANTHROPIC_DEFAULT_SONNET_MODEL_NAME: "claude-sonnet-5",
  CLAUDE_CODE_MAX_CONTEXT_TOKENS: "1000000",
  DISABLE_COMPACT: "1",
};

const claudeCode = buildClaudeScript({ kind: "code", env: claudeEnv });
assert.match(
  claudeCode,
  /\.clawgod\/provider\.json/,
  "Claude Code script must update clawgod provider.json so wrappers cannot overwrite ANTHROPIC_BASE_URL",
);
assert.match(claudeCode, /"baseURL"/);
assert.match(claudeCode, /"apiKey"/);
assert.match(claudeCode, /"smallModel"/);
assert.match(claudeCode, /\/healthz/);
assert.match(claudeCode, /无法连接FFLOCore网关/);
assert.match(claudeCode, /FFLOCORE_CLAUDE_MODEL='claude-sonnet-5'/);
assert.match(claudeCode, /FFLOCORE_CLAUDE_MODEL_NAME='claude-sonnet-5'/);
assert.match(claudeCode, /CLAUDE_MEM_MODEL='claude-sonnet-5'/);
assert.match(claudeCode, /CLAUDE_MEM_SETTINGS="\$HOME\/\.claude-mem\/settings\.json"/);
assert.match(claudeCode, /worker-service\.cjs/);
assert.match(claudeCode, /"\$CLAUDE_MEM_WORKER" restart/);
assert.match(claudeCode, /claude --model "\$FFLOCORE_CLAUDE_MODEL"/);
assert.doesNotMatch(claudeCode, /claude-sonnet-4-5/);

const claudeDesktop = buildClaudeScript({ kind: "desktop", env: claudeEnv });
assert.doesNotMatch(
  claudeDesktop,
  /\.clawgod\/provider\.json/,
  "Claude Desktop script should not touch Claude Code wrapper config",
);

const codex = buildCodexScript({
  baseUrl: "http://127.0.0.1:9999",
  vkey: "sk_test",
  model: "glm-5.2",
  contextWindow: 1000000,
});
assert.match(codex, /\("model_provider", '"openai"'\)/);
assert.match(codex, /\("model", '"gpt-5\.5"'\)/);
assert.match(codex, /model_provider = "openai"/);
assert.match(codex, /model = "gpt-5\.5"/);
assert.match(codex, /model_provider = "custom"\nmodel = "\$\{MODEL\}"/);
assert.match(codex, /model_context_window = \$CTX/);
assert.match(
  codex,
  /exec zsh -lic 'codex --profile fflocore'/,
  "Codex script must exec straight into the fflocore profile, aligned with the Claude Code script",
);
assert.doesNotMatch(
  codex,
  /open -a "Codex"/,
  "Codex script should no longer auto-open the desktop app (that would still default to official openai)",
);
