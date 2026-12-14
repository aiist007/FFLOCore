# FFLOCore · API 接入指南

> 面向**拿到一把 VirtualKey 的开发者**。FFLOCore 是 OpenAI / Anthropic / Gemini 兼容的多协议网关：用你已有的 SDK，把 base URL 指向网关、API Key 换成发给你的 VirtualKey 即可，**无需改造业务代码**。

本文约定：`BASE = http://your-gateway:8080`（由运营方提供实际地址），`VK = sk_your_virtual_key`（你的 VirtualKey）。

---

## 1. 90 秒快速开始

把 OpenAI 调用的两处一改即可跑通：

```bash
curl $BASE/v1/chat/completions \
  -H "Authorization: Bearer $VK" \
  -H "Content-Type: application/json" \
  -d '{"model":"gpt-4o","messages":[{"role":"user","content":"你好"}]}'
```

返回标准 OpenAI `chat.completion` 响应，`model` 字段回显你请求的模型名。就这样——你已经在通过 FFLOCore 调用模型了。

---

## 2. 鉴权

VirtualKey 形如 `sk_xxxxxxxx…`。**一把 key 通吃四协议**，按你使用的协议放进对应的鉴权头：

| 协议入口 | 鉴权头 |
|---|---|
| OpenAI Chat / Responses | `Authorization: Bearer sk_...` |
| Anthropic Messages | `x-api-key: sk_...` |
| Gemini generateContent | `x-goog-api-key: sk_...` |
| `GET /v1/models` | 上述任一头皆可 |

**鉴权结果**：缺失 / 无效 key → `401`；key 被停用 → `403`；请求的模型不在你的白名单 → `403`；鉴权后端故障 → `503`。

> VirtualKey 是机密。请存入环境变量 / 密钥管理，**不要硬编码或提交到代码仓库**。泄漏后请立即联系运营方停用并换发。

---

## 3. 用官方 SDK 接入（推荐）

绝大多数 SDK 都支持覆盖 base URL，这是最省事的接入方式。

### OpenAI Python SDK

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://your-gateway:8080/v1",
    api_key="sk_your_virtual_key",
)

resp = client.chat.completions.create(
    model="gpt-4o",
    messages=[{"role": "user", "content": "你好"}],
)
print(resp.choices[0].message.content)
```

### OpenAI Node.js SDK

```javascript
import OpenAI from "openai";

const client = new OpenAI({
  baseURL: "http://your-gateway:8080/v1",
  apiKey: "sk_your_virtual_key",
});

const resp = await client.chat.completions.create({
  model: "gpt-4o",
  messages: [{ role: "user", content: "你好" }],
});
console.log(resp.choices[0].message.content);
```

### Anthropic Python SDK

```python
from anthropic import Anthropic

client = Anthropic(
    base_url="http://your-gateway:8080",
    api_key="sk_your_virtual_key",   # 经 x-api-key 头发送
)

msg = client.messages.create(
    model="claude-3-5-sonnet",
    max_tokens=1024,
    messages=[{"role": "user", "content": "hi"}],
)
print(msg.content)
```

---

## 4. 四协议入口（curl 参考）

### 4.1 OpenAI Chat Completions（基准）

```bash
curl $BASE/v1/chat/completions \
  -H "Authorization: Bearer $VK" -H "Content-Type: application/json" \
  -d '{"model":"gpt-4o","messages":[{"role":"user","content":"你好"}]}'
```

### 4.2 OpenAI Responses API

```bash
curl $BASE/v1/responses \
  -H "Authorization: Bearer $VK" -H "Content-Type: application/json" \
  -d '{"model":"gpt-4o","input":"用一句话解释 Rust 的所有权"}'
```

### 4.3 Anthropic Messages

```bash
curl $BASE/v1/messages \
  -H "x-api-key: $VK" -H "content-type: application/json" \
  -d '{"model":"claude-3-5-sonnet","max_tokens":1024,"messages":[{"role":"user","content":"hi"}]}'
```

### 4.4 Google Gemini generateContent

模型名在 **URL path**（不在 body），action 决定是否流式：

```bash
# 非流式
curl "$BASE/v1beta/models/gemini-1.5-pro:generateContent" \
  -H "x-goog-api-key: $VK" -H "Content-Type: application/json" \
  -d '{"contents":[{"parts":[{"text":"你好"}]}]}'

# 流式（SSE）
curl "$BASE/v1beta/models/gemini-1.5-pro:streamGenerateContent?alt=sse" \
  -H "x-goog-api-key: $VK" \
  -d '{"contents":[{"parts":[{"text":"讲个笑话"}]}]}'
```

### 4.5 列出可用模型 `GET /v1/models`

```bash
curl $BASE/v1/models -H "Authorization: Bearer $VK"
# → {"object":"list","data":[{"id":"gpt-4o","object":"model","owned_by":"fflocore"}, ...]}
```

只返回**你这把 key 能调用的**模型（按你的白名单过滤；空白名单 = 全部可用模型）。

### 4.6 Anthropic Token 计数 `POST /v1/messages/count_tokens`

预估入参 token 数，**纯本地估算、不调上游、不计费**：

```bash
curl $BASE/v1/messages/count_tokens \
  -H "x-api-key: $VK" -H "content-type: application/json" \
  -d '{"model":"claude-3-5-sonnet","messages":[{"role":"user","content":"hi"}]}'
# → {"input_tokens": N}
```

---

## 5. 流式（SSE）

- OpenAI / Anthropic：在请求体加 `"stream": true`。
- Gemini：使用 `:streamGenerateContent?alt=sse` action。

流式响应为 `text/event-stream`：

- **OpenAI**：`data: {chunk}` 多帧 + 结尾 `data: [DONE]`。
- **Anthropic**：事件类型化帧（`message_start` … `message_stop`）。
- **Gemini**：SSE 帧。

```python
# OpenAI Python SDK 流式
stream = client.chat.completions.create(
    model="gpt-4o",
    messages=[{"role": "user", "content": "写一首短诗"}],
    stream=True,
)
for chunk in stream:
    delta = chunk.choices[0].delta.content or ""
    print(delta, end="", flush=True)
```

> 请正常消费到流结束。客户端中途断连可能导致该次调用的用量统计不完整，请勿依赖此行为。

---

## 6. 错误码语义（客户端必读）

错误信封随协议而异，但 **HTTP 状态码语义统一**：

| 状态 | 含义 | 客户端应对 |
|---|---|---|
| **400** | 请求体非法 / 缺 model / 内容被安全策略拦截（`content_policy_violation`） | 修正请求；若被拦截说明内容触发了 PII / 越狱 / 审核策略 |
| **401** | 鉴权失败（缺失 / 无效 VirtualKey） | 检查 key 与鉴权头 |
| **403** | key 被停用，或模型不在你的白名单 | 联系管理员 |
| **402** | 预算超限（组织 / 团队 / 项目 / key 任一层硬阈触顶） | 等预算窗口重置，或联系管理员提额 |
| **429** | 限流（RPM / TPM 超限） | 读 **`Retry-After`** 头退避重试 |
| **404** | 路径 / action 错误（如 Gemini path 非法） | 检查 URL |
| **408** | 上游推理超时 | 重试 / 换更快的模型 |
| **502** | 内核 / 上游错误（已脱敏） | 重试 / 联系管理员 |
| **503** | 服务未就绪 / 鉴权 / 凭证后端不可用 | 退避重试 |
| **500** | 内部错误 | 联系管理员 |

各协议错误信封：

- **OpenAI**：`{"error":{"message","type"}}`（type 如 `invalid_request_error` / `authentication_error` / `permission_error` / `rate_limit_error`）
- **Anthropic**：`{"type":"error","error":{"type","message"}}`
- **Gemini**：`{"error":{"code","message","status"}}`（status 为 google.rpc.Code，如 `RESOURCE_EXHAUSTED` / `PERMISSION_DENIED`）

> 错误响应**不泄露**内部细节（上游名 / endpoint / SQL / 栈），统一脱敏为分类安全消息。

---

## 7. 限流与重试

限流为 per-VirtualKey 的 RPM（每分钟请求数）与 TPM（每分钟 token 数）。超限返回 **`429` + `Retry-After`** 头（四协议都保留此头）。

**建议的客户端策略**：

```python
import time, openai

def call_with_retry(client, **kwargs):
    for attempt in range(5):
        try:
            return client.chat.completions.create(**kwargs)
        except openai.RateLimitError as e:
            retry_after = float(getattr(e.response.headers, "get", lambda *_: 1)("retry-after") or 2 ** attempt)
            time.sleep(retry_after)
    raise RuntimeError("rate limited after retries")
```

对 `429` / `503` / `408` 做指数退避重试；对 `402`（预算）/ `403`（权限）**不要重试**——这些需要管理员介入。

---

## 8. 模型白名单

- 你的 VirtualKey 可能被限定一组 `allowed_models`。请求白名单外的模型 → `403 permission_error`。
- 用 `GET /v1/models` 查询你实际能调用的模型。
- 空白名单 = 不限制（可调用任意可用模型）。
- 若运营方启用了智能路由，你请求的模型可能被路由到等价 / 更经济的实际模型——响应头 `x-fflocore-selected-model` 可见实际选中的模型。

---

## 9. 内容安全对你的影响

运营方可能为你的组织配置了内容安全策略，这会**对你透明地**改写或拦截内容：

- **PII 脱敏**：请求中的邮箱 / 电话 / 卡号 / 证件号 / IP / api-key 等可能在转发上游前被脱敏；在可逆模式下，响应回到你手里时会还原。**留存库永远保存脱敏后的版本**。
- **越狱检测**：命中策略的提示 → `400` 拦截。
- **输出审核**：模型输出命中策略 → 拦截（流式下注入 `content_policy_violation` 错误帧并终止流）。

> 内容安全检测是**保守且有边界**的——请勿将其当作万能脱敏。敏感数据仍应在你的客户端侧自行最小化。

---

## 10. 响应头参考

非流式响应可能带以下路由头（当运营方启用 L3 路由时）：

| 响应头 | 含义 |
|---|---|
| `x-fflocore-selected-model` | 实际选中的模型（可能与你请求的不同，因智能路由） |
| `x-fflocore-route-kind` | 路由决策类型 |
| `x-fflocore-route-outcome` | 路由结果 |
| `x-request-id` | 本次请求的追踪 ID（排障时请提供给运营方） |

---

## 附：接入自查清单

1. ☑ base URL 已指向网关（OpenAI 协议记得带 `/v1`）。
2. ☑ API Key 已换成 VirtualKey，并放在正确的鉴权头。
3. ☑ 已处理 `429` + `Retry-After` 退避重试。
4. ☑ 对 `402` / `403` 做了非重试的告警分支。
5. ☑ VirtualKey 存于密钥管理，未硬编码。
6. ☑ 如调用的模型受白名单限制，已用 `GET /v1/models` 确认可用集。

> 遇到问题请向运营方提供失败请求的 `x-request-id` 与 HTTP 状态码。
