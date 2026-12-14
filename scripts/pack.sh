#!/usr/bin/env bash
# pack.sh — 在开发机上运行，预编译 Docker 镜像并打包可交付部署包
# 用法：cd FFLOCore && bash scripts/pack.sh
# 输出：../fflocore-deploy-<日期>.tar.gz（含预编译镜像，不含源码）
#
# 包内容：
#   - fflocore-gateway.tar    （预编译 Docker 镜像，含二进制 + 控制台前端）
#   - docker-compose.yml      （生产用，指向预编译镜像，无 build 指令）
#   - .env.example            （环境变量样板，install.sh 据此生成 .env）
#   - config/                 （空 providers.toml + 参考版；空 credential-rotation.toml
#                              与 model-library-overlay.toml —— 控制台可写，随整目录挂进容器）
#   - install.sh              （客户一键安装）
#   - docs/                   （部署指南）
#
# 不含：
#   - Rust/Node 源码、target/、node_modules/
#   - .env / secrets / .git / .claude

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

# ── 版本 ──
if command -v git &>/dev/null && git rev-parse --is-inside-work-tree &>/dev/null 2>&1; then
  VERSION=$(git describe --tags --always --dirty 2>/dev/null || echo "")
fi
VERSION=${VERSION:-$(date +%Y%m%d)}
STAMP=$(date +%Y%m%d)
PKG_NAME="fflocore-deploy-${STAMP}"
STAGING=$(mktemp -d)
STAGING_PKG="${STAGING}/${PKG_NAME}"
mkdir -p "$STAGING_PKG"

OUT_DIR=$(dirname "$ROOT")
OUT_FILE="${OUT_DIR}/${PKG_NAME}.tar.gz"

IMAGE_REPO="fflocore-gateway"
IMAGE_TAG="${IMAGE_REPO}:${VERSION}"
# ★包内 docker-compose.yml 引用的是 `:latest`★ —— 所以每个镜像 tar 必须**同时**含 `:latest` 这个 tag，
# 否则客户 `docker load` 后只有 `:${VERSION}`，compose 起栈当场 "image not found"。
# `docker save A B` 传两个 ref 指向同一 image ID = 一份层 + 两个 repo tag，不会翻倍体积。
IMAGE_LATEST="${IMAGE_REPO}:latest"
IMAGE_TAR="fflocore-gateway.tar"

# ── 参数解析 ──
MULTIARCH=false
for arg in "$@"; do
  case "$arg" in
    --multiarch) MULTIARCH=true ;;
    -h|--help)
      echo "用法: bash scripts/pack.sh [--multiarch]"
      echo "  --multiarch  构建 amd64+arm64 双架构镜像（兼容 Intel Mac，构建时间 ×2）"
      echo ""
      echo "环境变量:"
      echo "  CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/"
      echo "               容器内 cargo 走国内镜像。不设则自动探测——但探测走的是「宿主」网络，"
      echo "               与容器不同路；构建卡在拉 crates 不动时，显式设它。"
      exit 0
      ;;
  esac
done

# ── 前置：install.sh 必须存在（它是包的入口，缺了整个包没法用）──
# 历史教训：本脚本曾在最后一步才 `cp scripts/install.sh`，而该文件根本不存在 ——
# `set -e` 于是在 10~50 分钟的 Docker 构建**跑完之后**才炸。前置检查放最前面，失败即时。
if [ ! -f "$ROOT/scripts/install.sh" ]; then
  echo "✗ 缺少 scripts/install.sh —— 它是交付包的一键安装入口，无法打包" >&2
  exit 1
fi
for f in docs/deployment-lan-mac.md .env.prod.example; do
  if [ ! -f "$ROOT/$f" ]; then
    echo "✗ 缺少 $f —— 交付包依赖它" >&2
    exit 1
  fi
done

echo ""
echo "╔══════════════════════════════════════════╗"
echo "║  FFLOCore — 部署包打包                    ║"
echo "╚══════════════════════════════════════════╝"
echo ""
echo "  版本:     ${VERSION}"
echo "  架构:     $(if $MULTIARCH; then echo "amd64 + arm64（双架构）"; else echo "$(uname -m)（本机架构）"; fi)"
echo "  输出:     ${OUT_FILE}"
echo ""

# ── Step 1: 构建 Docker 镜像 ──
# ★控制台前端不在宿主上构建★：镜像自带完整的 node 阶段（Dockerfile 的 `FROM node:20-bookworm AS
# console` → npm ci → npm run build），而 .dockerignore 又把 `console/dist/` 排除出构建上下文 ——
# 宿主上先构建一遍，产物既进不了镜像、包内也无人消费，是纯粹白跑一趟，还让打包机凭空多一条 npm
# 硬依赖（没装 npm 的机器会当场死在 `npm ci`）。控制台的改动只要落在 console/ 源码里，镜像必带。
echo ">>> [1/3] 构建 Docker 镜像..."
echo "         镜像标签: ${IMAGE_TAG}（同时打 ${IMAGE_LATEST}）"
echo ""

# 检测国内网络
# ★探测点必须与构建点同网——这里恰恰不是★：镜像源是给**容器里**的 cargo 用的，而容器走 Docker VM
# 的网络栈，与宿主不是同一条路。实测本机：宿主 curl crates.io 通（于是这里判定"不用镜像"），容器里
# 却持续 `HTTP/2 PROTOCOL_ERROR`，cargo 一直 spurious-retry —— 构建卡在拉包上 35 分钟不动，既不报错
# 也不前进（`set -e` 也救不了，因为它没失败，只是慢）。故：**已显式设了 CARGO_REGISTRY_MIRROR 就一律
# 听它的**，自动探测只在没设时兜底。变量名沿用仓里既有约定（Dockerfile 的 ARG、
# docker-compose.prod.yml 的 `${CARGO_REGISTRY_MIRROR:-}`），不另造一套。
#   卡住时的解法：CARGO_REGISTRY_MIRROR=sparse+https://rsproxy.cn/index/ bash scripts/pack.sh
CARGO_MIRROR="${CARGO_REGISTRY_MIRROR:-}"
if [[ -n "$CARGO_MIRROR" ]]; then
  echo "         使用显式指定的 cargo 镜像源：${CARGO_MIRROR}"
elif ! curl -sS --connect-timeout 3 --max-time 5 https://crates.io/api/v1/crates/serde &>/dev/null 2>&1; then
  CARGO_MIRROR="sparse+https://rsproxy.cn/index/"
  echo "         国内网络，使用 rsproxy.cn 加速"
fi

BUILD_ARGS=""
if [[ -n "$CARGO_MIRROR" ]]; then
  BUILD_ARGS="--build-arg CARGO_REGISTRY_MIRROR=${CARGO_MIRROR}"
fi

if $MULTIARCH; then
  echo "         双架构构建（amd64 + arm64），首次约 30-50 分钟..."
  echo ""

  # 分两次构建（buildx --load 只能单架构）。每个架构各存一个 tar，
  # 每个 tar 内都把该架构的镜像**额外打上 :latest**，客户 load 谁谁就是 :latest。
  docker buildx build \
    --platform linux/amd64 \
    ${BUILD_ARGS} \
    -t "${IMAGE_TAG}-amd64" \
    -f Dockerfile \
    --load \
    "$ROOT"
  docker tag "${IMAGE_TAG}-amd64" "$IMAGE_LATEST"
  docker save "${IMAGE_TAG}-amd64" "$IMAGE_LATEST" -o "${STAGING_PKG}/fflocore-gateway-amd64.tar"

  docker buildx build \
    --platform linux/arm64 \
    ${BUILD_ARGS} \
    -t "${IMAGE_TAG}-arm64" \
    -f Dockerfile \
    --load \
    "$ROOT"
  docker tag "${IMAGE_TAG}-arm64" "$IMAGE_LATEST"
  docker save "${IMAGE_TAG}-arm64" "$IMAGE_LATEST" -o "${STAGING_PKG}/fflocore-gateway-arm64.tar"

  # 双架构下**不存在**不带后缀的 ${IMAGE_TAG}——底下 .deploy-version 若拿它 docker inspect 会
  # 在打包最后一步 set -e 退出（build 全白跑）。这里明确记下真实存在的两个 ref。
  IMAGE_REFS="${IMAGE_TAG}-amd64 ${IMAGE_TAG}-arm64"
  IMAGE_LABEL="${IMAGE_TAG}-{amd64,arm64}"

else
  echo "         本机架构构建（$(uname -m)），首次约 10-20 分钟..."
  echo ""

  docker build \
    ${BUILD_ARGS} \
    -t "${IMAGE_TAG}" \
    -f Dockerfile \
    "$ROOT"

  docker tag "${IMAGE_TAG}" "$IMAGE_LATEST"
  docker save "${IMAGE_TAG}" "$IMAGE_LATEST" -o "${STAGING_PKG}/${IMAGE_TAR}"

  IMAGE_REFS="${IMAGE_TAG}"
  IMAGE_LABEL="${IMAGE_TAG}"
fi

echo ""
echo ">>> [1/3] 镜像构建完成"

# ── Step 2: 组装包 ──
echo ">>> [2/3] 组装部署包..."

# 镜像体积：双架构下 ${IMAGE_TAR} 并不存在（两个 -<arch>.tar 才是），直接 du 它会 set -e 当场退出。
if $MULTIARCH; then
  IMAGE_SIZE=$(du -ch "${STAGING_PKG}"/fflocore-gateway-*.tar | tail -1 | cut -f1)
  echo "         镜像: fflocore-gateway-{amd64,arm64}.tar (${IMAGE_SIZE})"
else
  IMAGE_SIZE=$(du -h "${STAGING_PKG}/${IMAGE_TAR}" | cut -f1)
  echo "         镜像: ${IMAGE_TAR} (${IMAGE_SIZE})"
fi

# docker-compose（无 build 指令，只用 image）
# ★与 docker-compose.prod.yml 保持同一套口径★：FFLOCORE_* 变量名、/etc/fflocore/ 挂载路径、9999 端口。
# 任何一处漂回旧名，客户装出来的都是「起得来但限流/预算/缓存静默全关」的哑栈。
cat > "$STAGING_PKG/docker-compose.yml" << 'COMPEOF'
# FFLOCore 生产栈（预编译镜像版）
# 用法：docker compose up -d --remove-orphans   （install.sh 已生成同目录的 .env）
#
# 镜像通过 install.sh 的 docker load 导入，无需构建。

# ★项目名必须显式钉死★：不钉则回落成目录 basename——客户把包解到不同目录、或换个名字重解一次，
# 就会起出**全新一套空容器空卷**，旧数据静默孤儿化。卷名同理，下面 volumes 段逐个钉 name。
name: fflocore

services:
  gateway:
    image: fflocore-gateway:latest
    env_file: [.env]
    environment:
      # 口令取自 .env 的 POSTGRES_PASSWORD，须 URL-safe（install.sh 用 openssl rand -hex，恒 URL-safe）。
      DATABASE_URL: postgres://pantheon:${POSTGRES_PASSWORD}@postgres:5432/pantheon
      FFLOCORE_REDIS_URL: redis://redis:6379
    # ★以宿主目录属主的 uid:gid 运行★：镜像默认用户是非 root 的 fflocore（uid 999），而下面两个 bind mount
    # 在 Linux 宿主上保留宿主属主 —— uid 999 写不进属主为安装者的 ./config、./secrets，控制台配模型/填
    # 上游 key 全线 EACCES。install.sh 已按 id -u / id -g 写进 .env，客户无需关心。
    user: "${FFLOCORE_UID:?缺 FFLOCORE_UID：请重新运行 bash install.sh 让它补齐（或手工设成 id -u 的输出）}:${FFLOCORE_GID:?缺 FFLOCORE_GID：请重新运行 bash install.sh 让它补齐（或手工设成 id -g 的输出）}"
    # ★必须整目录可写挂载：不能挂单个文件，更不能 :ro★——否则「空白部署 + 控制台现场配置」这条主线是断的。
    # 控制台落配置走「同目录 .tmp + rename」原子写；挂单文件时 rename 覆盖挂载点 EBUSY，非 root 用户
    # 连 .tmp 都建不出来（EACCES，更早一步就死，去掉 :ro 也不救）。网关另在 providers.toml 同目录写
    # claude-desktop-3p.json，挂单文件时它落进容器自有层、一重建就丢。
    volumes:
      - ./config:/etc/fflocore/config
      - ./secrets:/etc/fflocore/secrets
    depends_on:
      postgres: { condition: service_healthy }
      redis: { condition: service_healthy }
    healthcheck:
      test: ["CMD", "curl", "-fsS", "http://localhost:9999/healthz"]
      interval: 10s
      timeout: 3s
      retries: 5
      start_period: 20s
    restart: unless-stopped
    stop_grace_period: 130s
    ports:
      - "9999:9999"

  postgres:
    image: postgres:17-alpine
    # 库名/用户名沿用 pantheon：与 docker-compose.prod.yml、.env.prod.example 同口径，
    # 换名会让按文档手工部署过的客户升级时指向空库。
    environment:
      POSTGRES_USER: pantheon
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:?须在 .env 设强口令}
      POSTGRES_DB: pantheon
    volumes:
      - fflocore_pg:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U pantheon -d pantheon"]
      interval: 5s
      timeout: 3s
      retries: 10
    restart: unless-stopped

  redis:
    image: redis:7-alpine
    volumes:
      - fflocore_redis:/data
    healthcheck:
      test: ["CMD", "redis-cli", "ping"]
      interval: 5s
      timeout: 3s
      retries: 10
    restart: unless-stopped

volumes:
  # 显式钉名：数据身份与项目名/目录名解绑，重装或换目录都指向同一份数据。
  fflocore_pg:
    name: fflocore_pg
  fflocore_redis:
    name: fflocore_redis
COMPEOF

# 环境变量样板（install.sh 据此生成 .env；用仓库里维护的那份，避免两处漂移）
cp "$ROOT/.env.prod.example" "$STAGING_PKG/.env.example"

# 空白 config
mkdir -p "$STAGING_PKG/config"
cat > "$STAGING_PKG/config/providers.toml" << 'TOMLEOF'
# FFLOCore — 空白 Provider 配置
# 模型将通过控制台「添加模型」向导在线接入。
# 参考配置见 providers.toml.reference。
TOMLEOF

# 参考 provider 配置
if [ -f "$ROOT/config/providers.toml" ]; then
  cp "$ROOT/config/providers.toml" "$STAGING_PKG/config/providers.toml.reference"
fi

# 另两份控制台可写的运行期配置（.env.example 里已默认启用两者的路径，指向 /etc/fflocore/config/）。
# 与 install.sh 里的模板一字不差：install.sh 用 `[ ! -f ]` 守卫，包里已带则原样不动，二者不会打架。
# ★这里只写空模板，绝不 cp 开发机的同名文件★：轮换池是每机各异的运行期状态，把开发机的池编排
# 打进客户包里，等于让客户的网关去轮一批他根本没有的槽（fail-fast 直接拒启）。
cat > "$STAGING_PKG/config/credential-rotation.toml" << 'TOMLEOF'
# FFLOCore — 凭证轮换池（同一家多把 Key 逐请求轮询 = 负载均衡）
# 经控制台「凭证」页编辑，改完即时生效、无需重启网关。
# 键 = 池 base（provider 条目 `dynamic::<base>` 引用的那个槽），值 = 轮询成员槽表（须 >= 2 个）。
# 例：sensenova_api_key = ["sensenova_api_key", "sensenova2_api_key"]
# 注意：这里写的是**槽名**，不是 API Key 本身——真实 Key 经控制台填入 secrets/tenant-credentials.toml。

[rotation]
TOMLEOF

cat > "$STAGING_PKG/config/model-library-overlay.toml" << 'TOMLEOF'
# FFLOCore — 模型库 overlay（控制台「模型库」页改价 / 改 context window / 改能力后写在这里）
# 叠加在镜像内置价表之上；留空 = 全部沿用内置值。请经控制台修改（手改需重启网关才生效）。
# 改动前的旧版快照存于 model-library-overlay.toml.history/（留最近 20 版，控制台可一键回滚）。
TOMLEOF

# 空白 secrets 占位
mkdir -p "$STAGING_PKG/secrets"
touch "$STAGING_PKG/secrets/tenant-credentials.toml"

# install.sh
cp "$ROOT/scripts/install.sh" "$STAGING_PKG/install.sh"
chmod +x "$STAGING_PKG/install.sh"

# 部署文档
mkdir -p "$STAGING_PKG/docs"
cp "$ROOT/docs/deployment-lan-mac.md" "$STAGING_PKG/docs/"

# 版本标记（双架构下逐 ref 记一行——两个架构是两个不同的 image ID，记一个 sha 是假账）
{
  echo "version=${VERSION}"
  for ref in $IMAGE_REFS; do
    echo "image=${ref}"
    echo "image_sha=$(docker inspect --format='{{.Id}}' "$ref" | cut -d: -f2 | head -c 12)"
  done
  echo "packed_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "packed_by=$(whoami)@$(hostname)"
} > "$STAGING_PKG/.deploy-version"

# ── 打 tar.gz ──
echo ">>> [3/3] 压缩打包..."
(cd "$STAGING" && tar czf "$OUT_FILE" "$PKG_NAME")
rm -rf "$STAGING"

SIZE=$(du -h "$OUT_FILE" | cut -f1)

echo ""
echo "╔══════════════════════════════════════════╗"
echo "║  打包完成 ✓                               ║"
echo "╚══════════════════════════════════════════╝"
echo ""
echo "  文件:     ${OUT_FILE}"
echo "  大小:     ${SIZE}"
echo "  镜像:     ${IMAGE_LABEL} (${IMAGE_SIZE})"
echo "  含源码:   否（仅预编译镜像 + 配置模板）"
echo ""
echo "交付客户："
echo "  1. 发送 ${PKG_NAME}.tar.gz"
echo "  2. 客户执行："
echo "     tar xzf ${PKG_NAME}.tar.gz"
echo "     cd ${PKG_NAME}"
echo "     bash install.sh"
echo ""
