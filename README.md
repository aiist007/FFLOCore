# FFLOCore

> **企业级 LLM 网关与治理中枢（Rust 路径）** · 私有化部署 · 四协议兼容 · 五层治理
> *Enterprise-grade, privately-deployed LLM gateway & governance hub, written in Rust.*

FFLOCore 是 FFLO·百工三层架构的**底座层**：把企业内分散的大模型调用收敛到一个自包含网关——对上以 OpenAI / Anthropic / Gemini 原生协议兼容接入，对下统一路由 40+ 家国产与海外 provider，并在热路径上叠加鉴权、计量、预算、限流、内容安全（Guardrail/PII）、审计留存六层治理。混合架构：嵌入 [TensorZero](https://github.com/tensorzero/tensorzero)（Apache-2.0）作 L4 可靠性内核，围绕它自建 L0–L3、L5–L6 治理层。

**定位**：Apache-2.0 开源 · 私有化部署优先 · 面向企业内网的自托管治理网关。
*Open source under Apache-2.0; self-hosted by design.*

---

## 核心能力

| 维度 | 能力 |
|---|---|
| **多协议入口** | OpenAI Chat/Responses、Anthropic Messages、Gemini generateContent —— 一把 VirtualKey 通吃四协议；`GET /v1/models` 模型发现 |
| **多模型路由** | 40+ provider 矩阵；有序 failover + retry/backoff/jitter；条件路由 + 语义降本路由（进程内 embedding） |
| **多租户治理** | Org→Team→Project→VirtualKey 四级层级 + 行级隔离；RBAC（auditor / finance / operator / superadmin + 内容读取 break-glass） |
| **成本与配额** | 四维成本归因账本 + 分层预算硬/软闸 + per-VKey RPM/TPM 限流 |
| **内容安全** | 进程内 PII 脱敏 / 越狱检测 / 输出审核链（per-org 策略，可逆 surrogate 还原） |
| **审计留存** | append-only 审计；分档（off / metadata / full）内容留存；GDPR 级联删除 |
| **私有化部署** | 单镜像两套部署：Docker Compose（pilot）+ Kubernetes/Helm（GA）；cosign 签名 + SBOM 供应链 |

## 架构速览

数据面（热路径、无状态）与控制面（有状态）分离。19-crate workspace，除 `fflocore-kernel` 外全部 kernel-free。

| 层 | 职责 | 代表 crate |
|---|---|---|
| **L0 网关/边缘** | 四协议 HTTP 入口、VKey 鉴权头解析、trace 注入、SSE 流式 | `fflocore-gateway` `fflocore-config` |
| **L1 IR** | 中立 hub-and-spoke 中间表示，适配器 O(M×N)→O(M+N) | `fflocore-ir` |
| **L2 Guardrail** | PII / 越狱 / 输出审核链（pre + post + restore） | `fflocore-guardrail` |
| **L3 路由** | 条件 + 语义降本路由（`decide` 永不失败，默认 shadow） | `fflocore-routing` |
| **L4 内核** | 嵌入 TensorZero：有序 failover、retry、动态凭证注入 | `fflocore-kernel` `fflocore-providers` |
| **L5 租户+计量+密钥** | 层级隔离、四维账本、分层预算、限流、按 org 凭证解析 | `fflocore-tenancy` `fflocore-metering` `fflocore-secrets` |
| **L6 审计+可观测+留存** | append-only 审计、Prometheus/OTLP、分档留存 | `fflocore-audit` `fflocore-observability` `fflocore-retention` |

> 一次请求的端到端生命周期（鉴权→限流→预算→guardrail→路由→内核调用→post 审核→计量/留存）见 [`docs/usage-manual.md` §0.2](docs/usage-manual.md)。

## 快速开始（pilot · Docker Compose）

```bash
cp .env.prod.example .env.prod        # 设强随机 URL-safe POSTGRES_PASSWORD + FFLOCORE_ADMIN_TOKEN
mkdir -p secrets                       # gitignore；真实上游 key 只放这
$EDITOR secrets/tenant-credentials.toml
$EDITOR config/providers.toml          # L4 内核 provider 配置（非密、入仓）

# 起核心栈（gateway + postgres + redis）
docker compose --env-file .env.prod -f docker-compose.prod.yml up -d --build --remove-orphans
```

起栈后：`http://<host>:9999/` 控制台、`/healthz`·`/readyz` 探针、四协议 API、`/metrics`、`/admin/*`（带 admin token）。
留存 full 档、语义路由 sidecar 为可选 overlay，详见 [部署手册](docs/deployment.md)。

调用（OpenAI 兼容，把 base_url 指向网关、key 换成 VirtualKey）：

```bash
curl http://<host>:9999/v1/chat/completions \
  -H "Authorization: Bearer sk_your_virtual_key" -H "Content-Type: application/json" \
  -d '{"model":"gpt-4o","messages":[{"role":"user","content":"你好"}]}'
```

完整接入见 [对外 API 接入指南](docs/external/api-integration-guide.md)。

## 文档导航

文档分**对外（external/）**与**对内（internal/）**两大体系，完整地图见 **[`docs/INDEX.md`](docs/INDEX.md)**。

**对外 / 交付**（接入方、客户、合作方）

- [产品说明书](docs/external/product-overview.md) — 产品定位、能力总览、适用场景
- [API 接入指南](docs/external/api-integration-guide.md) — 接入方开发者 Quickstart：鉴权、四协议、流式、错误码
- [私有化部署要求](docs/external/deployment-requirements.md) — 环境 / 资源 / 网络前置
- [安全与合规白皮书](docs/external/security-whitepaper.md) — 数据驻留、BYOK、留存分档、GDPR、SOC2 映射
- [常见问题 FAQ](docs/external/faq.md)

**对内 / 研发运维**（导航见 [`docs/internal/README.md`](docs/internal/README.md)）

- 产品需求 [`PRD.md`](docs/PRD.md) · 架构蓝图 [`architecture.md`](docs/architecture.md) · 系统设计 [`system-design.md`](docs/system-design.md) · 技术实现 [`tech-doc.md`](docs/tech-doc.md)
- 代码级使用说明书 [`usage-manual.md`](docs/usage-manual.md)（管理员 + 用户双视角，事实源）
- 工程上手 [`onboarding.md`](docs/onboarding.md) · 部署 [`deployment.md`](docs/deployment.md) · 运维手册 [`runbooks/`](docs/runbooks/)
- 架构决策 [`adr/`](docs/adr/)（18 篇）· 安全治理 [`security-governance.md`](docs/security-governance.md) · SOC2 映射 [`soc2-control-mapping.md`](docs/soc2-control-mapping.md)
- 版本变更 [`CHANGELOG.md`](CHANGELOG.md)

## 构建

```bash
cargo build       # 编译
cargo test        # 测试（含触库集成测试需 PG/Redis/CH）
cargo clippy      # lint
```

国内构建务必加速：设 `CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/` 走稀疏镜像（直连 crates.io 可达数十分钟）。

## 技术栈

Rust（axum / tokio / sqlx / rustls） · PostgreSQL（控制面） · Redis（热路径计数） · ClickHouse + S3/R2（留存分析与冷对象） · 可选 HashiCorp Vault（凭证后端） · TensorZero（L4 内核，git+rev 依赖）。

## 许可与合规

本仓采用 [LICENSE](LICENSE)；第三方依赖声明见 [`THIRD-PARTY-NOTICES.md`](THIRD-PARTY-NOTICES.md) / [`THIRD-PARTY-LICENSES.html`](THIRD-PARTY-LICENSES.html) 与 [`NOTICE`](NOTICE)。L4 内核 TensorZero 为 Apache-2.0（可闭源分发，P0 已核验）。供应链：镜像 cosign keyless 签名 + SBOM/provenance attestation。

> FFLOCore 的设计文档历史上以中文为主。英文入口见 [`docs/onboarding.md`](docs/onboarding.md)。
