# ADR 0004 — 控制台生产托管拓扑（网关内嵌 ServeDir 同源）

> 版本：v1.0｜2026-06-06｜状态：Accepted（用户拍板「网关内嵌 ServeDir」）
> 范围：控制台（webui）并入 main 后的生产托管缺口①；落实 [`specs/2026-06-06-console-packaging-design.md`](../superpowers/specs/2026-06-06-console-packaging-design.md) §3。

## 1. 背景（Context）

控制台（Vite+React+TS）经 [PR #24](https://github.com/aiist007/FFLOCore/pull/24)/[#25](https://github.com/aiist007/FFLOCore/pull/25) 并入 main，但仅 dev 可跑（vite proxy 同源代理到网关）。`vite build` 出的 `dist/` 静态资源在生产**无处可挂**：网关 `build_router` 无任何静态路由 / fallback（仅探针 + 四协议入口 + admin + `/metrics`）。需定生产托管拓扑。

约束：对内私有化、pilot ROI 优先、最小手术；网关当前**未挂 CORS**（dev 靠 vite proxy 同源绕开）。

## 2. 决策（Decision）

**网关内嵌 `ServeDir` 同源托管**：网关据 `FFLOCORE_WEBUI_DIR`（指向 `dist/`）条件挂 `fallback_service(ServeDir::new(dir))`，镜像现有 `/metrics` 的 main.rs 条件挂载法。显式 API/探针/admin/metrics 路由先匹配；未命中才落 ServeDir（`GET /` → `index.html`、静态资源直出）。未配 `FFLOCORE_WEBUI_DIR` → 不挂、维持纯 API 行为。

- 浏览器只与网关**同源**通信（复刻 dev vite-proxy 模型）→ **零 CORS**。
- 单一二进制部署物（网关同时服务 UI + API）。
- 零 AppState churn、零 `build_router` 签名改动；tower-http 开在树 `fs` feature（零新 crate）。

**未知路径 → 404（不做 SPA index 兜底）**：控制台是 tab-state SPA（`useState<ViewKey>` 切视图，无客户端 URL 路由），从不深链，故**不**配 `not_found_service(index.html)` 兜底——未知路径直返 404，对无路由 SPA 更正确（typo 的 URL 应 404、而非静默返回应用壳）。实现期实测：tower-http 对嵌套未知路径（`/a/b/c`）本就直返 404、不入 `not_found_service`，进一步印证兜底无意义。若未来控制台引入客户端路由，再加 `not_found_service` 兜底。

## 3. 备选与权衡（Alternatives Considered）

| 备选 | 否决理由 |
|---|---|
| **独立静态站（nginx/CDN）+ 网关放开 CORS** | 多一个部署物；网关须挂 CORS 中间件（预检/凭证跨源/admin-token 跨源暴露），攻击面更大；与 dev 同源模型不一致。pilot ROI 低。 |
| **ServeDir + `not_found_service(index.html)` SPA 兜底** | 控制台无客户端路由、不深链，兜底无收益；且 tower-http 对嵌套未知路径不入兜底（实测返 404）。未知路径 404 更正确。 |
| **不做（继续仅 dev）** | 控制台无法 pilot 交付。 |

## 4. 后果（Consequences）

**正面**
- 零 CORS 攻击面；单一部署物；dev/prod 同源一致；依赖零新增（`fs` 是在树 tower-http feature）。
- 纯 API 部署不配 `FFLOCORE_WEBUI_DIR` 即零影响（向后兼容）。

**成本 / 须知**
- 静态 fallback 在 `.layer(...)` 之后挂载 → 不经 timeout/trace/request-id/metrics 层（与 `/metrics` 同款取舍；静态资源无需观测、`track_request_metrics` 本就只计四协议入口）。
- 行为：未知路径 `GET` → 404（与挂载前一致、非回归）。未知非 GET/HEAD（如打错的 `POST /v1/...`）→ ServeDir 对非 GET/HEAD 返 `405`（原 404）；真实四协议入口不受影响（显式路由先匹配）。
- 静态资源缓存头（index no-cache / hashed immutable）留 pilot 后优化（tower-http 默认值先用）。

## 相关文档
| 文档 | 关系 |
|---|---|
| [`specs/2026-06-06-console-packaging-design.md`](../superpowers/specs/2026-06-06-console-packaging-design.md) | 本 ADR 落实其 §3；缺口②③ 同批 |
| [`console/README.md`](../../console/README.md) | 生产托管运行说明 |
| [`adr/0002`](0002-observability-stack-prometheus-otlp.md) | `/metrics` 条件挂载范式来源 |

---

*ADR 0004｜v1.0｜2026-06-06｜FFLO·百工 FFLOCore · 控制台生产托管拓扑*
