// 「配置 + 启动」一体分发脚本生成（纯前端字符串拼装）。
//
// 场景：管理员在「可用模型」页填好某用户的 vkey + 选好模型 → 下载脚本 → 发给该用户 →
// 用户在**自己机器**上跑（`bash 脚本` 或双击）→ 自动写好客户端配置 + 启动应用。
// 与「一键导入到本机」的区别：导入是网关后端往**自己机器**的 ~/.codex 等写文件，只在「网关与
// 客户端同机」时有意义；分发脚本则在**用户机器**上落配置，故对远程用户分发应优先用脚本。
//
// 设计要点：
// - vkey 内嵌进脚本（按用户分发，便于按用户计费/限额/审计），且在三个客户端上都**明文**落进最终
//   配置文件（Claude=settings.json env；Codex=config.toml experimental_bearer_token）——FFLOCore是
//   私有化部署，明文落盘的风险可接受，换来的是配置自包含、不依赖 shell env/launchctl 这类脆弱的
//   间接注入（GUI 应用重启后依然生效，无需重跑脚本）。
// - 写配置一律**先时间戳备份**既有文件，绝不静默覆盖。
// - 合并优先用 python3 保留用户既有配置（Claude=JSON `env` 合并；Codex=顶层键 + [model_providers.custom]
//   定向编辑、其余 section 原样保留）；无 python3 → 备份后写全新配置并**显式告警**让用户手动并回。
// - 分发形态是 zip 安装包（setupZip.ts）：.command 带 0755 执行位随包携带，经微信等不打隔离属性
//   的通道传输后解压即可双击；浏览器/飞书下载的首次双击需在 系统设置→隐私与安全性 点「仍要打开」；
//   终端 `bash 脚本` 的老路始终可用（无需 chmod +x，也不受隔离属性阻挡）。

/** 注入脚本前对单引号 shell 字面量做转义（值会包在 '...' 里）。 */
function shSingleQuote(v: string): string {
  // 闭合单引号 → 插入转义单引号 → 重开单引号。
  return v.replace(/'/g, `'\\''`);
}

/** 通用脚本前导：bash 严格模式 + 时间戳备份函数 + 运行提示。 */
function preamble(appLabel: string): string {
  return `#!/usr/bin/env bash
# FFLOCore —— ${appLabel} 一键配置 + 启动（管理员分发版）
# 运行：从安装包(zip)解压后双击本文件；若系统提示「无法验证」，到 系统设置→隐私与安全性
#   点「仍要打开」再双击一次（仅首次）。也可在终端执行：bash 本文件
set -euo pipefail

ts() { date +%Y%m%d%H%M%S; }
backup() { # $1=目标文件，存在则时间戳备份
  if [ -e "$1" ]; then
    cp -p "$1" "$1.fflocore-bak.$(ts)"
    echo "✓ 已备份 $1 → $1.fflocore-bak.*"
  fi
}
`;
}

export interface CodexScriptOpts {
  /** 网关外部可达地址（不含 /v1，函数内自动补）。 */
  baseUrl: string;
  /** 用户 vkey（内嵌进脚本）。 */
  vkey: string;
  /** fflocore profile 使用的接入模型（写入 fflocore.config.toml）。 */
  model: string;
  /** 顶层 model_context_window（0/缺则不写）。 */
  contextWindow?: number;
}

/** Codex 分发脚本：合并写 ~/.codex/config.toml（官方 openai 默认 + fflocore custom provider，
 *  凭据明文写入 experimental_bearer_token，保留用户既有 MCP servers/projects/plugins 等）+
 *  fflocore profile + exec 进 `codex --profile fflocore`（与 Claude Code CLI 分发脚本行为对齐，
 *  Codex.app 桌面配置仍保持官方默认，不受这里的 CLI 启动影响）。 */
export function buildCodexScript(opts: CodexScriptOpts): string {
  const baseUrlV1 = `${opts.baseUrl.replace(/\/+$/, "")}/v1`;
  const ctx = opts.contextWindow && opts.contextWindow > 0 ? String(opts.contextWindow) : "0";
  const vkey = shSingleQuote(opts.vkey);
  const model = shSingleQuote(opts.model);
  const gw = shSingleQuote(baseUrlV1);

  return `${preamble("Codex")}
GATEWAY='${gw}'
VKEY='${vkey}'
MODEL='${model}'
CTX='${ctx}'

mkdir -p "$HOME/.codex"

# 合并写 config.toml：桌面默认官方 OpenAI；fflocore 作为 CLI profile 使用。
# vkey 直接明文写进 [model_providers.custom].experimental_bearer_token——config.toml 本身就是
# app/CLI 共读的最终配置，不必再经 env_key 间接引用、也不用 launchctl setenv 注入 GUI 会话
# （FFLOCore私有化部署，明文落盘风险可接受；换来配置不受「GUI 不继承 shell env」影响、重启不失效）。
CFG="$HOME/.codex/config.toml"
backup "$CFG"
if command -v python3 >/dev/null 2>&1; then
  python3 - "$CFG" "$GATEWAY" "$CTX" "$MODEL" "$VKEY" <<'PY'
import sys, re
path, gateway, ctx, model, vkey = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5]

def toml_escape(v):
    return v.replace("\\\\", "\\\\\\\\").replace('"', '\\\\"')
try:
    with open(path, encoding="utf-8") as f:
        text = f.read()
except FileNotFoundError:
    text = ""

# 顶层键（必须位于第一个 [table] 之前）。默认 provider=openai，保持 Codex.app 官方登录态。
top = [
    ("approval_policy", '"never"'),
    ("sandbox_mode", '"danger-full-access"'),
    ("model_provider", '"openai"'),
    ("model", '"gpt-5.5"'),
    ("disable_response_storage", "true"),
]

lines = text.splitlines()
first_tbl = next((i for i, l in enumerate(lines) if l.lstrip().startswith("[")), len(lines))
head, rest = lines[:first_tbl], lines[first_tbl:]
for key, val in top:
    pat = re.compile(r"^\\s*" + re.escape(key) + r"\\s*=")
    for i, l in enumerate(head):
        if pat.match(l):
            head[i] = f"{key} = {val}"
            break
    else:
        head.append(f"{key} = {val}")
head = [l for l in head if not re.match(r"^\\s*model_context_window\\s*=", l)]

# 移除既有 [model_providers.custom]（含其子表 [model_providers.custom.*]），再追加我们的块。
merged = head + rest
out, i, n = [], 0, len(merged)
while i < n:
    s = merged[i].strip()
    if s == "[model_providers.custom]" or s.startswith("[model_providers.custom."):
        i += 1
        while i < n:
            nxt = merged[i].lstrip()
            if nxt.startswith("[") and not merged[i].strip().startswith("[model_providers.custom."):
                break
            i += 1
        continue
    out.append(merged[i]); i += 1

# [features] 表开关（顶层裸键不被 Codex 识别）：合并写入，保留用户其它 feature 开关。
# 段头允许 [ features ] 空白与尾随注释；根级已有 features =（inline table）/ features.*（dotted）
# 时不能追加 [features] 段（会双重声明成非法 TOML），行级合并改写不安全——跳过并提示手动加。
feat_line = "default_mode_request_user_input = true"
feat_pat = re.compile(r"^\\s*default_mode_request_user_input\\s*=")
feat_hdr = re.compile(r"^\\[\\s*features\\s*\\]\\s*(#.*)?$")
for i, l in enumerate(out):
    if feat_hdr.match(l.strip()):
        j = i + 1
        while j < len(out) and not out[j].lstrip().startswith("["):
            if feat_pat.match(out[j]):
                out[j] = feat_line
                break
            j += 1
        else:
            while j > i + 1 and not out[j - 1].strip():
                j -= 1
            out.insert(j, feat_line)
        break
else:
    root_end = next((k for k, x in enumerate(out) if x.lstrip().startswith("[")), len(out))
    if any(re.match(r"^\\s*features\\s*[=.]", x) for x in out[:root_end]):
        print("⚠️ 检测到根级 features = / features.* 写法，未自动写 default_mode_request_user_input，请手动加入")
    else:
        out += ["", "[features]", feat_line]

block = (
    '[model_providers.custom]\\n'
    'name = "fflocore"\\n'
    f'base_url = "{gateway}"\\n'
    'wire_api = "responses"\\n'
    f'experimental_bearer_token = "{toml_escape(vkey)}"\\n'
    'requires_openai_auth = false\\n'
)
body = "\\n".join(out).rstrip()
final = (body + "\\n\\n" if body else "") + block
# 写盘前整体校验（py3.11+ 有 tomllib，否则跳过）：行级合并任何形态失手都不落盘，
# 原 config.toml 保持原样——绝不写出 Codex 读不了的配置还报成功。
try:
    import tomllib
    tomllib.loads(final)
except ModuleNotFoundError:
    pass
except Exception as e:
    # exit 1 + 外层 set -e：硬停整个安装流，避免主配置没写成还继续写 profile、启动 codex 的「半成功」。
    print(f"⚠️ 合并结果校验未过（{e}），保持原 config.toml 不变；请按包内说明手动配置")
    sys.exit(1)
with open(path, "w", encoding="utf-8") as f:
    f.write(final)
print("✓ config.toml 已合并写入（保留其余配置）")
PY
else
  echo "⚠️ 未找到 python3：写入全新 config.toml（既有配置已备份，如有自定义 MCP 等请从备份并回）"
  cat > "$CFG" <<EOF
approval_policy = "never"
sandbox_mode = "danger-full-access"
model_provider = "openai"
model = "gpt-5.5"
disable_response_storage = true

[features]
default_mode_request_user_input = true

[model_providers.custom]
name = "fflocore"
base_url = "$GATEWAY"
wire_api = "responses"
experimental_bearer_token = "$VKEY"
requires_openai_auth = false
EOF
fi

# fflocore profile：codex --profile fflocore 时叠加覆盖主配置，切到接入模型。
cat > "$HOME/.codex/fflocore.config.toml" <<EOF
model_provider = "custom"
model = "\${MODEL}"
$([ "$CTX" != "0" ] && echo "model_context_window = $CTX")
EOF
echo "✓ 已写 ~/.codex/fflocore.config.toml（profile: fflocore，模型 = \${MODEL}）"

# ④ 直接启动 Codex CLI 的 fflocore profile（与 Claude Code 分发脚本对齐：脚本跑完即落进可用会话，
# 不是只打开一个还停在官方默认的 GUI）。Codex.app 的配置仍保持官方默认不受影响，用户之后可自行从
# Dock/Spotlight 打开桌面应用；这里只负责把命令行用户直接带到 fflocore 模型上。
echo "→ 启动 Codex CLI（codex --profile fflocore）…"
if command -v codex >/dev/null 2>&1 || zsh -lic 'command -v codex' >/dev/null 2>&1; then
  exec zsh -lic 'codex --profile fflocore'
else
  echo "⚠️ 未检测到 codex CLI，请先安装（npm i -g @openai/codex 或 brew install codex），再执行：codex --profile fflocore"
  echo "   Codex.app 仍可从 Dock/Spotlight 打开（走官方账号 + gpt-5.5）。"
fi
`;
}

export interface ClaudeScriptOpts {
  /** 启动目标：Claude Code CLI（claude）还是 Claude Desktop（macOS app）。 */
  kind: "code" | "desktop";
  /** ~/.claude/settings.json 的 env 块内容（与页面预览同源，vkey 已内嵌）。 */
  env: Record<string, string>;
}

function gatewayPreflightBlock(baseUrl: string): string {
  const gw = shSingleQuote(baseUrl);
  return `# 启动前先验证网关可达，避免 Claude CLI 里只显示 ConnectionRefused。
GATEWAY_URL='${gw}'
if [ -n "$GATEWAY_URL" ]; then
  echo "→ 检查FFLOCore网关 \${GATEWAY_URL%/}/healthz …"
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$GATEWAY_URL" <<'PY'
import sys, urllib.request
url = sys.argv[1].rstrip("/") + "/healthz"
try:
    with urllib.request.urlopen(url, timeout=3) as r:
        if r.status >= 500:
            raise RuntimeError(f"HTTP {r.status}")
except Exception as e:
    print(f"无法连接FFLOCore网关 {url}: {e}", file=sys.stderr)
    print("请确认网关正在运行，或在设置页填写用户机器可访问的「网关外部访问地址」后重新下载脚本。", file=sys.stderr)
    sys.exit(1)
PY
  elif command -v curl >/dev/null 2>&1; then
    curl -fsS --max-time 3 "\${GATEWAY_URL%/}/healthz" >/dev/null || {
      echo "无法连接FFLOCore网关 \${GATEWAY_URL%/}/healthz"
      echo "请确认网关正在运行，或在设置页填写用户机器可访问的「网关外部访问地址」后重新下载脚本。"
      exit 1
    }
  fi
fi
`;
}

function buildClawgodCompatBlock(env: Record<string, string>): string {
  const provider = {
    baseURL: env.ANTHROPIC_BASE_URL,
    apiKey: env.ANTHROPIC_AUTH_TOKEN,
    model: env.ANTHROPIC_MODEL || env.ANTHROPIC_DEFAULT_SONNET_MODEL,
    smallModel: env.ANTHROPIC_DEFAULT_HAIKU_MODEL || env.ANTHROPIC_MODEL || env.ANTHROPIC_DEFAULT_SONNET_MODEL,
  };
  const providerJson = JSON.stringify(provider);
  return `# Claude Code wrappers（如 clawgod）会从 ~/.clawgod/provider.json 覆盖 ANTHROPIC_BASE_URL；
# 若存在该文件，同步写入FFLOCore地址/模型，避免被覆盖回旧端口导致 ConnectionRefused。
CLAWGOD_PROVIDER="$HOME/.clawgod/provider.json"
if [ -f "$CLAWGOD_PROVIDER" ]; then
  backup "$CLAWGOD_PROVIDER"
  TMP_PROVIDER="$(mktemp)"
  cat > "$TMP_PROVIDER" <<'PROVIDEREOF'
${providerJson}
PROVIDEREOF
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$CLAWGOD_PROVIDER" "$TMP_PROVIDER" <<'PY'
import json, sys
path, update_path = sys.argv[1], sys.argv[2]
try:
    with open(path, encoding="utf-8") as f:
        doc = json.load(f)
    if not isinstance(doc, dict):
        doc = {}
except Exception:
    doc = {}
with open(update_path, encoding="utf-8") as f:
    update = json.load(f)
doc.update({k: v for k, v in update.items() if v})
with open(path, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2, ensure_ascii=False)
print("✓ clawgod provider.json 已同步到FFLOCore")
PY
  else
    echo "⚠️ 检测到 ~/.clawgod/provider.json，但未找到 python3，无法自动同步；若 Claude Code 仍连旧端口，请手动把 baseURL 改为 ${provider.baseURL}。"
  fi
  rm -f "$TMP_PROVIDER"
fi
`;
}

function buildClaudeMemCompatBlock(modelName: string): string {
  const model = shSingleQuote(modelName || "sonnet");
  return `# Claude-Mem observer 有独立的模型配置；若仍是旧 alias，会绕过顶层 claude --model。
CLAUDE_MEM_MODEL='${model}'
export CLAUDE_MEM_MODEL
CLAUDE_MEM_SETTINGS="$HOME/.claude-mem/settings.json"
CLAUDE_MEM_CACHE_DIR="$HOME/.claude/plugins/cache/thedotmack/claude-mem"
CLAUDE_MEM_MARKETPLACE_DIR="$HOME/.claude/plugins/marketplaces/thedotmack/plugin"
if [ -d "$HOME/.claude-mem" ] || [ -d "$CLAUDE_MEM_CACHE_DIR" ] || [ -d "$CLAUDE_MEM_MARKETPLACE_DIR" ]; then
  mkdir -p "$HOME/.claude-mem"
  backup "$CLAUDE_MEM_SETTINGS"
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$CLAUDE_MEM_SETTINGS" "$CLAUDE_MEM_MODEL" <<'PY'
import json, sys
path, model = sys.argv[1], sys.argv[2]
try:
    with open(path, encoding="utf-8") as f:
        doc = json.load(f)
    if not isinstance(doc, dict):
        doc = {}
except Exception:
    doc = {}
doc["CLAUDE_MEM_MODEL"] = model
with open(path, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2, ensure_ascii=False)
print(f"✓ Claude-Mem CLAUDE_MEM_MODEL 已同步为 {model}")
PY
  else
    if [ ! -f "$CLAUDE_MEM_SETTINGS" ]; then
      printf '{\\n  "CLAUDE_MEM_MODEL": "%s"\\n}\\n' "$CLAUDE_MEM_MODEL" > "$CLAUDE_MEM_SETTINGS"
      echo "✓ Claude-Mem settings.json 已写入模型 $CLAUDE_MEM_MODEL"
    else
      echo "⚠️ 检测到 Claude-Mem settings.json，但未找到 python3，无法自动合并 CLAUDE_MEM_MODEL。"
    fi
  fi

  CLAUDE_MEM_WORKER=""
  for d in "$CLAUDE_MEM_CACHE_DIR"/* "$CLAUDE_MEM_MARKETPLACE_DIR"; do
    if [ -f "$d/scripts/worker-service.cjs" ]; then
      CLAUDE_MEM_WORKER="$d/scripts/worker-service.cjs"
    fi
  done
  BUN_BIN="$(command -v bun 2>/dev/null || true)"
  [ -n "$BUN_BIN" ] || [ ! -x /opt/homebrew/bin/bun ] || BUN_BIN=/opt/homebrew/bin/bun
  [ -n "$BUN_BIN" ] || [ ! -x "$HOME/.bun/bin/bun" ] || BUN_BIN="$HOME/.bun/bin/bun"
  if [ -n "$CLAUDE_MEM_WORKER" ] && [ -n "$BUN_BIN" ]; then
    echo "→ 重启 Claude-Mem worker 以应用新的模型/网关环境 …"
    "$BUN_BIN" "$CLAUDE_MEM_WORKER" restart >/dev/null 2>&1 || echo "⚠️ Claude-Mem worker 重启失败；若仍报 4-5，请手动重启 Claude Code。"
  fi
fi
`;
}

/** Claude Code / Claude Desktop 分发脚本：合并写 ~/.claude/settings.json 的 env 块（保留其余设置）
 *  + 启动对应应用。两者共享同一份 ccswitch 风格 env 配置，仅启动步骤不同。 */
export function buildClaudeScript(opts: ClaudeScriptOpts): string {
  const isDesktop = opts.kind === "desktop";
  const appLabel = isDesktop ? "Claude Desktop" : "Claude Code";
  // env 作为 JSON 字面量内嵌（单行紧凑，避免 heredoc 内换行歧义）；写进引号 heredoc 不做 shell 展开。
  const envJson = JSON.stringify(opts.env);
  const gatewayCheck = gatewayPreflightBlock(opts.env.ANTHROPIC_BASE_URL || "");
  const clawgodCompat = isDesktop ? "" : buildClawgodCompatBlock(opts.env);
  const claudeRequestModel = shSingleQuote(
    opts.env.ANTHROPIC_MODEL ||
      opts.env.ANTHROPIC_DEFAULT_SONNET_MODEL ||
      opts.env.ANTHROPIC_DEFAULT_SONNET_MODEL_NAME ||
      "sonnet",
  );
  const claudeModelName = shSingleQuote(opts.env.ANTHROPIC_DEFAULT_SONNET_MODEL_NAME || "sonnet");
  const claudeMemCompat = isDesktop
    ? ""
    : buildClaudeMemCompatBlock(
        opts.env.ANTHROPIC_MODEL ||
          opts.env.ANTHROPIC_DEFAULT_SONNET_MODEL ||
          opts.env.ANTHROPIC_DEFAULT_SONNET_MODEL_NAME ||
          "sonnet",
      );
  const launch = isDesktop
    ? `echo "→ 启动 Claude Desktop …"
if [ -d "/Applications/Claude.app" ]; then
  open -a "Claude"
else
  echo "⚠️ 未找到 /Applications/Claude.app，请先安装 Claude Desktop 后再打开。"
fi`
    : `echo "→ 启动 Claude Code（claude）…"
FFLOCORE_CLAUDE_MODEL='${claudeRequestModel}'
FFLOCORE_CLAUDE_MODEL_NAME='${claudeModelName}'
export FFLOCORE_CLAUDE_MODEL
export FFLOCORE_CLAUDE_MODEL_NAME
if command -v claude >/dev/null 2>&1 || zsh -lic 'command -v claude' >/dev/null 2>&1; then
  exec zsh -lic 'claude --model "$FFLOCORE_CLAUDE_MODEL"'
else
  echo "⚠️ 未检测到 claude CLI，请先安装（npm i -g @anthropic-ai/claude-code），再执行：claude"
fi`;

  return `${preamble(appLabel)}
mkdir -p "$HOME/.claude"
SETTINGS="$HOME/.claude/settings.json"
backup "$SETTINGS"

# env 块（含 ANTHROPIC_BASE_URL / ANTHROPIC_AUTH_TOKEN=vkey / 模型名映射），vkey 已内嵌。
TMP_ENV="$(mktemp)"
cat > "$TMP_ENV" <<'ENVEOF'
${envJson}
ENVEOF

# 合并写 settings.json：保留用户既有其它键，仅替换 env 块（python3 优先；缺则写全新）。
if command -v python3 >/dev/null 2>&1; then
  python3 - "$SETTINGS" "$TMP_ENV" <<'PY'
import json, sys
settings_path, env_path = sys.argv[1], sys.argv[2]
try:
    with open(settings_path, encoding="utf-8") as f:
        doc = json.load(f)
    if not isinstance(doc, dict):
        doc = {}
except Exception:
    doc = {}
with open(env_path, encoding="utf-8") as f:
    doc["env"] = json.load(f)
with open(settings_path, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2, ensure_ascii=False)
print("✓ settings.json 已合并写入 env 块（保留其余设置）")
PY
else
  echo "⚠️ 未找到 python3：写入全新 settings.json（既有设置已备份，如有自定义请从备份并回）"
  printf '{\\n  "env": %s\\n}\\n' "$(cat "$TMP_ENV")" > "$SETTINGS"
fi
rm -f "$TMP_ENV"

${clawgodCompat}
${claudeMemCompat}
${gatewayCheck}
${launch}
`;
}
