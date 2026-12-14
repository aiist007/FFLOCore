# syntax=docker/dockerfile:1.7
# FFLOCore 网关生产镜像：多阶段自包含（网关二进制 + 控制台 dist 同源）。
# 安全 R11/F5：TensorZero 走 git+rev 依赖（rev 钉死在 Cargo.toml、Cargo.lock 锁 SHA），cargo build 时
# 自行 fetch 并校验——builder 不再手工 clone，rev 单一事实源随 COPY 进来的 Cargo.{toml,lock} 走。
# 须 BuildKit（默认开；旧 docker 用 DOCKER_BUILDKIT=1）。见 docs/adr/0005 / docs/deployment.md。

# ---- stage 1：控制台静态资源（vite build → dist/）----
# 审计 R3/F7：构建在维护的 console/（取代废弃的 webui/，2026-06-07 弃用）——否则生产镜像托管的是
# 不受安全审查的旧控制台，console/ 的加固（CSP / token 整改等）永远到不了发布产物。
FROM node:22-bookworm AS console
WORKDIR /build/console
COPY console/package.json console/package-lock.json ./
RUN npm ci
COPY console/ ./
RUN npm run build

# ---- stage 2：网关二进制（cargo build --release，离线无需 DB）----
FROM rust:1.94.1-bookworm AS builder
WORKDIR /build
# 仅拷构建必需（不带 .cargo/ → 用默认 crates.io、不绑 CN 镜像）。
# config/ 必须拷：fflocore-discovery 编译期 `include_str!("../../../config/discovery/native_prices.cn.toml")`
# （codex 复核 P1）——builder 缺它则 cargo build 在编译 discovery 时即失败。运行时镜像仍不烤 config（运行期挂载注入）。
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ ./crates/
COPY config/ ./config/
# 可选国内加速：传 `--build-arg CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/` 走国内稀疏镜像
# （默认空 = 直连 crates.io，保持镜像可移植、对齐 CI）。CN 网络直连 crates.io「约 12s/连接必卡死」
# （见本机 .cargo/config.toml）→ 本地/国内构建务必传此 arg，否则依赖下载极慢。
ARG CARGO_REGISTRY_MIRROR=
RUN if [ -n "$CARGO_REGISTRY_MIRROR" ]; then \
      mkdir -p .cargo \
      && printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "%s"\n[net]\ngit-fetch-with-cli = true\n' "$CARGO_REGISTRY_MIRROR" > .cargo/config.toml; \
    fi
# 可选限制并行编译任务数（防低内存 Docker VM OOM；默认空 = 按 CPU 数）。release 并行 rustc + 最终链接
# fflocore-gateway（嵌入整棵 TZ）内存峰值高——Docker Desktop 默认内存（如 ~4GB）可能在最后链接时
# `cannot allocate memory` → 传 `--build-arg BUILD_JOBS=1`（或 2）降并行；大内存机/CI 留空跑满。
# 名字**不能**叫 CARGO_BUILD_JOBS——那是 cargo 保留 env：Docker 会把空 ARG 导成空 env，cargo 直接读到
# 空值即 `could not parse ''` 报错（与 -j 无关）。故用 BUILD_JOBS、仅在非空时拼 `-j`。
ARG BUILD_JOBS=
# BuildKit cache mount 缓 registry+git+target（TZ 源码编译重；git db 缓 TZ/durable/mime 的 cargo git fetch）；
# binary 须在同一 RUN 内拷出 cache mount（否则 target 缓存层不进镜像、下游 COPY 取不到——经典坑）。
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    JOBS=""; if [ -n "$BUILD_JOBS" ]; then JOBS="-j $BUILD_JOBS"; fi; \
    cargo build --locked --release -p fflocore-gateway $JOBS \
    && cp /build/target/release/fflocore-gateway /build/fflocore-gateway

# ---- stage 3：运行时（debian-slim，非 root，含 CA + healthcheck 客户端）----
FROM debian:bookworm-slim AS runtime
# ca-certificates：rustls 校验上游 HTTPS 证书链（漏则全员上游 TLS 失败）。
# curl：容器内 healthcheck 客户端（slim 无 curl/wget）。
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --system --no-create-home --shell /usr/sbin/nologin fflocore
COPY --from=builder /build/fflocore-gateway /usr/local/bin/fflocore-gateway
COPY --from=console /build/console/dist /srv/console
ENV FFLOCORE_BIND=0.0.0.0:9999 \
    FFLOCORE_WEBUI_DIR=/srv/console
EXPOSE 9999
USER fflocore
ENTRYPOINT ["fflocore-gateway"]
