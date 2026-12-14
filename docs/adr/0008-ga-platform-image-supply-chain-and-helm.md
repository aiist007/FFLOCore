# ADR 0008 — GA 平台化（CI 多架构镜像供应链 + 镜像签名 + Helm chart）

> 版本：v1.1｜2026-06-07｜状态：Accepted（用户拍板：仅竖网关外部连接串 / cosign keyless 公共 Rekor / 本轮真推 GHCR；**多架构经实测修订**：amd64 默认 + arm64 按需，见 §2/§3）
> 范围：把 pilot 的「自包含镜像 + turnkey compose」（[`adr/0005`](0005-production-deployment-topology.md)）**升格到 GA 平台化**——
> CI 自动 build + push **多架构镜像**到 registry、**镜像签名**、**k8s/Helm chart** 让网关在集群一键部署。
> 落实 [`specs/2026-06-07-ga-platform-design.md`](../superpowers/specs/2026-06-07-ga-platform-design.md)。
> 承 [`adr/0004`](0004-console-static-hosting.md)（单镜像同源托管）+ [`adr/0005`](0005-production-deployment-topology.md)（部署拓扑底座）。

## 1. 背景
PR #28（ADR 0005）已交付自包含多阶段镜像 + turnkey compose + SIGTERM + 启动期幂等迁移，单机 pilot 可发。
但 GA 运维缺三块：① 镜像**靠手动 `docker build`**、无自动供应链、无 registry 分发；② 镜像**无签名/无溯源**，
下游无法验真；③ 只有 compose、**无 k8s 一键部署物**。本 ADR 定这三块的 GA 拓扑。
**硬约束 = ADR 0005「GA 不过度工程」红线**：按需最小，不造平台帝国（无 operator/CRD/mesh/GitOps）。

## 2. 决策
- **Registry**：GitHub Container Registry（`ghcr.io/aiist007/fflocore`）。与代码同源、Actions 内置 `GITHUB_TOKEN`
  `packages: write` 即可推、无需额外密钥；对内私有化下包默认 private。
- **CI 供应链**：**独立** `.github/workflows/release.yml`（**不改 `ci.yml`**，避免与未来 ci 改动冲突）。
  触发 = `push: tags v*` + `release: published` + `workflow_dispatch`（**绝不挂 `pull_request`/`push: branches`**——
  免每 PR 都 build 重镜像，呼应 [`ci-trigger`] 范围纪律）。~~复用 ci.yml 的「clone vendored TZ 钉 `TENSORZERO_REV`」配方~~
  *（更新 2026-06-10 安全 R11/F5：TZ 已切 git+rev 依赖，clone 配方与 `TENSORZERO_REV` 同步已废除。）*
- **多架构**：`docker buildx` + QEMU 模拟（`docker/setup-qemu-action` + `docker/setup-buildx-action` + `docker/build-push-action`），
  **默认仅 `linux/amd64`**（每次发版快，~20min）；**arm64 经 `workflow_dispatch` 传 `platforms=linux/amd64,linux/arm64` 按需出**。
  〔v1.1 修订〕初定「每次双架构」，但**实测 arm64 走 QEMU 模拟编译整棵 TZ 单步 >3h（趋近 6h job 硬超时）、私有仓按分钟计费**，
  不实用 → 改 amd64 默认 + arm64 按需。多架构能力仍在（buildx `--platform`），只是不默认每次跑。GHA cache（`type=gha`）缓 BuildKit 层。
- **签名**：**cosign keyless OIDC**（`sigstore/cosign-installer` + `cosign sign --yes <digest>`，`id-token: write`）——
  以 GitHub Actions 工作负载身份签，**无长期密钥**；签名记录写**公共 Rekor** 透明日志（`rekor.sigstore.dev`）。
  workflow 内自带 `cosign verify`（钉 `--certificate-identity-regexp` + `--certificate-oidc-issuer`）做自检。
- **溯源**：build-push-action 输出 `provenance: true` + SBOM（`sbom: true`）attestation，随 manifest 推 GHCR（GA-tier 可验来源）。
- **编排**：**Helm chart**（`deploy/helm/fflocore/`），**仅竖网关**（Deployment + Service +〔可选〕Ingress + ConfigMap〔非密〕
  + Secret〔从 values 或 `existingSecret` 引用，**绝不烤明文**〕+ ServiceAccount +〔可选〕HPA）。探针挂 `/healthz`（liveness）
  + `/readyz`（readiness，附 L4 内核态）；`terminationGracePeriodSeconds` 留 SIGTERM 优雅排空；`FFLOCORE_WEBUI_DIR`
  烤在镜像（`/srv/console`）默认带 UI。
- **PG/Redis**：**外部/既有实例**，经 values 连接串注入（`externalDatabase.url` / `externalRedis.url`）。chart **不竖**
  StatefulSet——呼应 ADR 0005「Vault 文档化而非默认竖有状态服务」精神；集群内自起 PG/Redis 写成文档化选项（Bitnami subchart / 托管实例）。

## 3. 备选与权衡
| 维度 | 选定 | 否决 |
|---|---|---|
| 多架构 | QEMU buildx，**amd64 默认 + arm64 按需**（dispatch 传 platforms） | ①**每次双架构**——实测 arm64 QEMU 编译整棵 TZ 单步 >3h、趋近 6h 硬超时，私有仓计费分钟，否决；②原生 runner matrix（amd64+`ubuntu-*-arm`）——私有仓 arm64 托管 runner 须付费计划/计费分钟，留作常态 arm64 的未来升级路径；③cross-compile（amd64 runner 上 `--target aarch64`）——Dockerfile 改动大、TZ C 依赖交叉编译有风险，后置 |
| 编排 | Helm chart | kustomize（模板能力弱、values 注入不便）；裸 manifest（无参数化、无 release 生命周期） |
| PG/Redis | 外部连接串、不竖 | 默认内置 StatefulSet/subchart（默认竖有状态服务、额外维护面、违 ADR 0005 精神；写成可选文档） |
| 签名 | cosign keyless + 公共 Rekor | 密钥对（引入须管理的长期密钥，与「无长期密钥」相悖）；keyless `--no-tlog-upload`（无公共日志但失透明可验性）。**取舍**：pilot 镜像非机密，digest+身份入公共 Rekor 的元数据外泄可接受、换标准可验性 |
| registry | GHCR | 自建 registry（多一套运维）；Docker Hub（私有配额、与代码源割裂） |
| 触发 | tag/release/dispatch | 挂 PR/push-branch（每 PR build 重镜像、耗 CI；ci.yml 已守此纪律） |
| 范围红线 | 仅 chart + workflow | operator/CRD/service mesh/GitOps（ADR 0005 红线，pilot 多为单实例/小集群、过度工程） |

## 4. 后果
**正面**：tag 即出**已签名、多架构、可溯源**镜像；运维 `helm install` 一键部署、`cosign verify` 验真；
单部署物（镜像带 UI+API）；密钥经 k8s Secret 注入、不烤镜像/chart；GA 与 pilot compose 同一镜像、同源一致。
**成本/须知**：
- ~~**`TENSORZERO_REV` 现四处须同步**：`ci.yml` env / `release.yml` env / 根 `Cargo.toml` 注释 / `Dockerfile` ARG（改一处须同步四处）~~
  （更新 2026-06-10 安全 R11/F5：单一事实源 = 根 `Cargo.toml` git+rev / `Cargo.lock` 锁 SHA，四处同步已废除）。
- arm64 走 QEMU 极慢（**实测单步 >3h、趋近 6h job 超时**）→ 按需而非每次发版；amd64 默认每次发版 ~20min。需常态 arm64 可后续升原生 arm64 runner（付费）或 cross-compile。
- keyless 签名把镜像 digest + 工作流身份写公共 Rekor 透明日志（已权衡接受）。
- chart 不竖 PG/Redis → 运维须自备库并填连接串（外部托管/集群内 subchart，文档化）。
- **Rust/crate 零改动**：本 ADR 纯运维交付（CI/Helm/docs），不碰 `crates/`。

## 相关
| 文档 | 关系 |
|---|---|
| [`specs/2026-06-07-ga-platform-design.md`](../superpowers/specs/2026-06-07-ga-platform-design.md) | 本 ADR 落实之 |
| [`adr/0005`](0005-production-deployment-topology.md) | 部署拓扑底座（镜像配方 / boot-migrate / SIGTERM 复用之） |
| [`adr/0004`](0004-console-static-hosting.md) | 单镜像同源托管前提 |
| [`deployment.md`](../deployment.md) | 运行手册（加 GA / k8s 段） |

---
*ADR 0008｜v1.0｜2026-06-07｜FFLO·百工 FFLOCore · GA 平台化镜像供应链 + Helm*
