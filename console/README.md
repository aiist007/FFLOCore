# FFLOCore · 网关控制台 Web UI

FFLO·百工 FFLOCore 网关的前端控制台，覆盖网关对外暴露的**控制面 + 数据面核心功能**。
纯前端（Vite + React + TS），**不改动任何 Rust crate**，开发期经 Vite 代理同源转发到网关，
与主程序库的 Rust 开发完全隔离。

## 覆盖的核心功能

| 视图 | 对应网关能力 | 端点 |
| --- | --- | --- |
| **概览** | 健康/就绪探针、L4 内核状态 | `GET /healthz`、`GET /readyz` |
| **发现向导** | Provider 自动发现：探活协议端点 → 拉模型库 → 合种子能力/价格 → 出 TZ 配置草稿 + 覆盖缺口 | `POST /admin/providers` |
| **Playground** | 四协议入口直连（非流式 + SSE 流式） | `POST /v1/chat/completions`、`/v1/responses`、`/v1/messages`、`/v1beta/models/{m}:generateContent` |
| **连接设置** | 网关基址/虚拟 Key 配置；L4 内核热重载 | `POST /admin/reload` |

## 运行

需要先把网关跑起来（默认 `0.0.0.0:9999`）：

```fish
# 仓库根目录；带配置启动才会装载 L4 内核（Playground 推理需 ready）
set -x FFLOCORE_TZ_CONFIG config/providers.toml
cargo run -p fflocore-gateway
```

再起前端开发服务器：

```fish
cd console
npm install
npm run dev   # → http://localhost:5174
```

Vite 把 `/healthz`、`/readyz`、`/admin`、`/v1`、`/v1beta` 代理到网关。
网关不在默认端口时用环境变量覆盖代理目标：

```fish
FFLOCORE_GATEWAY=http://127.0.0.1:9000 npm run dev
```

## 构建 / 校验

```fish
npm run typecheck   # tsc 严格类型检查
npm run build       # 产出 dist/（静态资源，可由任意静态服务器托管）
```

## 生产托管（同源，零 CORS）

`npm run build` 产出 `dist/` 后，把它交网关**同源托管**（无需独立静态服务器、无需 CORS）：

```fish
set -x FFLOCORE_WEBUI_DIR console/dist
set -x FFLOCORE_TZ_CONFIG config/providers.toml
cargo run -p fflocore-gateway        # 控制台与 API 同在 :9999
```

网关把 `dist/` 挂为 fallback：显式 API/探针/admin 路由先匹配，`GET /` 返 `index.html`、静态资源直出；
未知路径返 404（控制台是 tab-state SPA、无客户端路由，无需 SPA 兜底）。未配 `FFLOCORE_WEBUI_DIR`
时网关维持纯 API（不挂静态）。决策依据见
[`docs/adr/0004-console-static-hosting.md`](../docs/adr/0004-console-static-hosting.md)。

容器化生产部署（自包含镜像 + turnkey compose）见 [`docs/deployment.md`](../docs/deployment.md)。

## 设计说明

- **基址为空 = 同源**：默认走 dev proxy，浏览器只与 Vite 同源通信，绕开网关当前未挂 CORS 的限制。
  在「连接设置」填绝对地址可直连，但需网关侧放开 CORS。
- **虚拟 Key 仅存本地**：各协议 Key 存于浏览器 `localStorage`，仅用于直连调试；不上送、不落库。
  网关 L0 当前只解析虚拟 Key 头供归因，上游真实密钥由网关以 env（`*_API_KEY`）注入。
- **发现只推荐**：向导产出的 TZ 草稿不改活配置；审核合并进 `config/providers.toml` 后，
  到「连接设置」热重载内核（需启动时已设 `FFLOCORE_TZ_CONFIG`）生效。
