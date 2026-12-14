#!/usr/bin/env bash
# install.sh — FFLOCore 交付包一键安装（在**客户机器**上、解压后的包目录里运行）
#
#   tar xzf fflocore-deploy-*.tar.gz && cd fflocore-deploy-* && bash install.sh
#
# 自动完成 docs/deployment-lan-mac.md 的步骤 3-6：
#   前置检查 → 生成密钥 → 生成 .env / 空白配置 → docker load 预编译镜像 → 起栈 → 健康验证
#
# ★幂等★：重复运行安全，用于**升级**（发新包 → 解压 → 再跑一次）。已存在的 .env 绝不覆盖
# （覆盖 = 换掉 admin token 和 PG 口令，而 PG 卷里的库还认旧口令 → 网关连不上库，装成砖）。
#
# 本脚本由 scripts/pack.sh 拷进交付包；仓库内直接跑没有意义（包内才有镜像 tar 和 compose）。

set -euo pipefail

PKG_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$PKG_DIR"

GATEWAY_URL="http://localhost:9999"
HEALTH_TIMEOUT=180   # 秒；首次启动含 PG 建表迁移

say()  { printf '%s\n' "$*"; }
step() { printf '\n>>> %s\n' "$*"; }
die()  { printf '\n✗ %s\n' "$*" >&2; exit 1; }

say ""
say "╔══════════════════════════════════════════╗"
say "║  FFLOCore 网关 — 一键安装                 ║"
say "╚══════════════════════════════════════════╝"
if [ -f .deploy-version ]; then
  say "  包版本: $(grep -m1 '^version=' .deploy-version | cut -d= -f2-)"
fi
say "  目录:   ${PKG_DIR}"

# ── 步骤 1：前置条件 ──────────────────────────────────────────────
step "[1/6] 检查前置条件"

# ★不能用 root / sudo 跑本脚本★：下面会把 `id -u`/`id -g` 写进 .env 当作容器的运行身份（compose 的
# `user:`）。root 跑出来就是 0:0，于是顶掉镜像里刻意设的非 root 用户 fflocore，网关进程在容器内变成
# root —— 一层加固白丢，而且丢得毫无提示。macOS 上装 Docker Desktop 本就不需要 sudo；Linux 上若非
# sudo 不能用 docker，正解是把自己加进 docker 组，而不是整个安装都用 root 跑。
if [ "$(id -u)" -eq 0 ]; then
  die "请不要用 root（或 sudo）运行本脚本。

    本脚本会把当前用户的 uid:gid 写进 .env，容器按这个身份运行；用 root 跑会让网关
    在容器内以 root 运行，抵消镜像里的非 root 加固。

    Linux 上若普通用户跑不了 docker，请先加入 docker 组再重来（需重新登录生效）：
      sudo usermod -aG docker \$USER
    macOS 的 Docker Desktop 无需 sudo，直接用你自己的账号跑即可。"
fi

command -v docker >/dev/null 2>&1 || die "未找到 docker。请先安装 Docker Desktop：https://www.docker.com/products/docker-desktop/"
docker info >/dev/null 2>&1 || die "Docker 已安装但未运行。请启动 Docker Desktop 后重跑本脚本。"
docker compose version >/dev/null 2>&1 || die "未找到 docker compose v2（旧版 docker-compose 不支持本包的 compose 语法）。请升级 Docker Desktop。"
command -v openssl >/dev/null 2>&1 || die "未找到 openssl（用于生成强口令）。macOS 自带；Linux 请装 openssl 包。"
command -v curl >/dev/null 2>&1 || die "未找到 curl（用于健康检查）。"

for f in docker-compose.yml .env.example; do
  [ -f "$f" ] || die "包内缺少 $f —— 部署包不完整，请向供应方重新索取。"
done
say "    docker / compose / openssl / curl 就绪 ✓"

# 端口占用早检：9999 被占时 compose 会在起栈最后一刻才失败，不如现在说清楚。
if command -v lsof >/dev/null 2>&1 && lsof -nP -iTCP:9999 -sTCP:LISTEN >/dev/null 2>&1; then
  if docker compose ps --status running 2>/dev/null | grep -q gateway; then
    say "    9999 端口被本包已在运行的网关占用（升级场景，正常）"
  else
    # 不建议「改 compose 的 ports 映射」——本脚本的健康检查地址是写死的 9999，改了映射会让
    # 下面的验证段一直超时、看起来像装失败（codex 复审指出的自相矛盾建议）。
    die "9999 端口已被其他进程占用。请先停掉占用方后重跑本脚本。"
  fi
fi

# ── 步骤 2：生成密钥 ──────────────────────────────────────────────
step "[2/6] 生成密钥"

if [ -f .env ]; then
  say "    .env 已存在，保留原有密钥（升级路径，不覆盖）✓"
  NEW_INSTALL=false
  # ★但缺的键要补★：下面几个键都是后加的，旧版本装出来的 .env 里没有。补键 ≠ 换密钥，幂等安全
  # （已有值一律不动）。两类后果不同，都得补：
  #   · FFLOCORE_UID/GID —— compose 对它们是 `:?` 必填，不补则老客户一升级就**起不来**；
  #   · 两个路径键 —— 不补不影响启动，但控制台「改价」「改轮换池」会继续 409，等于升级了却没拿到
  #     本次真正交付的功能（静默半残，比起不来更难查——客户只会觉得"这功能坏的"）。
  ROTATION_PATH=/etc/fflocore/config/credential-rotation.toml
  BACKFILL=("FFLOCORE_UID=$(id -u)" "FFLOCORE_GID=$(id -g)" \
            "FFLOCORE_MODEL_LIBRARY_OVERLAY=/etc/fflocore/config/model-library-overlay.toml")
  # ★轮换池这一键要看情况补★：配了 ..._FILE 后**文件即唯一真源**，inline FFLOCORE_CREDENTIAL_ROTATION
  # 会被忽略（网关只 warn 一句）。若客户在用 inline 池，这里补上路径 = 让刚播种的**空**文件顶掉人家
  # 现有的池，轮换无声消失、全部流量压回一把 Key —— 正是代码里反复强调最不该静默的那类退化。
  # 故：有 inline 就不补，只提示迁移法；没有才补。
  INLINE_ROT=$(grep -m1 '^FFLOCORE_CREDENTIAL_ROTATION=' .env | cut -d= -f2-) || INLINE_ROT=""
  if [ -n "$INLINE_ROT" ]; then
    say "    ⚠ 检测到 inline FFLOCORE_CREDENTIAL_ROTATION，故意**不**补 ..._FILE"
    say "      （补了会让空文件顶掉你现有的轮换池）。想改用控制台管池，请手工三步："
    say "      ① 把池誊进 config/credential-rotation.toml；② 加 FFLOCORE_CREDENTIAL_ROTATION_FILE=${ROTATION_PATH}；③ 删掉 inline 那行。"
  else
    BACKFILL+=("FFLOCORE_CREDENTIAL_ROTATION_FILE=${ROTATION_PATH}")
  fi
  for kv in "${BACKFILL[@]}"; do
    k=${kv%%=*}
    # ★`|| v=""` 不能省★：键缺失时 grep 退 1，`set -euo pipefail` 下会当场终止脚本（同本文件下方
    # 那处 codex 复审抓到的坑，成因一致）。
    v=$(grep -m1 "^${k}=" .env | cut -d= -f2-) || v=""
    if [ -n "$v" ]; then
      continue                       # 已有值：一律不动
    fi
    if grep -q "^${k}=" .env; then
      # 键在但值为空（从 .env.example 直接拷来没填）：整行换掉。BSD/GNU 的 sed -i 语法不兼容，
      # 故走临时文件重写，并保持 600 权限。
      # `|| true`：若 .env 恰好只有这一行，grep -v 无输出即退 1，`set -e` 会当场终止（同族坑）。
      grep -v "^${k}=" .env > .env.tmp || true
      printf '%s\n' "$kv" >> .env.tmp
      chmod 600 .env.tmp
      mv .env.tmp .env
    else
      printf '%s\n' "$kv" >> .env    # 键整个不存在：直接追加
    fi
    say "    已补齐 ${k}=${kv#*=}（旧版 .env 缺此键）✓"
  done

  # ★这一条是改值、不是补键★：旧版 .env 里 FFLOCORE_TZ_CONFIG=/etc/fflocore/providers.toml，而本版
  # compose 把配置**整目录**挂到 /etc/fflocore/config/ —— 旧路径在容器里已不存在。上面的补键循环
  # 只补「缺失的键」，对这个「存在但值过时」的键一律 `continue`，够不着它。
  # 不迁移的后果特别阴：内核构建失败在设计上**不致命**（state/bootstrap.rs 明确如此，保证骨架总能起），
  # 于是网关照常启动、/healthz 照常 200，而 compose 的 healthcheck 打的正是 /healthz —— `docker compose ps`
  # 显示 healthy、本脚本也会一路报到「安装完成 ✓」，但**一个模型都没有**（只有 /readyz 说 degraded）。
  # 只改**恰好等于旧默认值**的那个串：客户自定义过路径的，保持原样不动。
  LEGACY_TZ_CONFIG=/etc/fflocore/providers.toml
  NEW_TZ_CONFIG=/etc/fflocore/config/providers.toml
  if grep -q "^FFLOCORE_TZ_CONFIG=${LEGACY_TZ_CONFIG}$" .env; then
    grep -v "^FFLOCORE_TZ_CONFIG=" .env > .env.tmp || true
    printf '%s\n' "FFLOCORE_TZ_CONFIG=${NEW_TZ_CONFIG}" >> .env.tmp
    chmod 600 .env.tmp
    mv .env.tmp .env
    say "    已迁移 FFLOCORE_TZ_CONFIG → ${NEW_TZ_CONFIG}（旧路径在新挂载下不存在，不改会变成「显示 healthy 但零模型」）✓"
  fi
else
  # ★升级陷阱★：卷名钉死为 fflocore_pg（跨目录、跨重装都指同一份数据），而 .env 是**按包目录**放的。
  # 客户照「解开新包再跑一次」升级时，新目录没有 .env → 这里会生成**新口令**；但 Postgres 对
  # 已初始化的卷**忽略** POSTGRES_PASSWORD（它只在 initdb 时生效）→ 库仍认旧口令，网关连不上库，
  # 当场装成砖，且旧的 admin token 也一并丢失。故：卷已存在但本目录无 .env，一律停下来。
  if docker volume inspect fflocore_pg >/dev/null 2>&1; then
    die "检测到已存在的数据卷 fflocore_pg，但当前目录没有 .env。

    这说明本机已装过 FFLOCore，而你在一个**新目录**里运行安装。直接装会生成新口令，
    但数据库仍然只认旧口令 —— 网关将连不上库，且原 admin token 丢失。

    升级请改用下面任一种：
      A) 就地升级（推荐）：把新包解压**覆盖到旧包目录**，在旧目录里执行 bash install.sh
      B) 换目录：先把旧目录的 .env、config/、secrets/ 拷贝进本目录，再执行 bash install.sh

    确实要全新安装并**丢弃既有数据**：
      docker volume rm fflocore_pg fflocore_redis   然后重跑本脚本"
  fi

  # hex 恒 URL-safe：口令要拼进 DATABASE_URL，含 @ : / ? # 会让连接串解析错乱。
  # 64 位 hex 也稳过网关的弱凭证护栏（≥16 字符、≥6 相异字符、不含 change-me/example 等占位串）——
  # 护栏是 fail-fast 的：口令太弱网关直接拒绝启动，而不是带病运行。
  PG_PASS=$(openssl rand -hex 32)
  ADMIN_TOKEN=$(openssl rand -hex 32)

  # 容器运行身份 = 当前安装者：config/ 与 secrets/ 是 bind mount，Linux 宿主上保留宿主属主，
  # 而镜像默认用户是 uid 999 的 fflocore —— 不对齐则控制台落配置全线 EACCES（装得起来但配不了模型）。
  # 样板里这两个键是**留空**的，compose 对空值同样 `:?` 拒起，故此处必须实填。
  sed -e "s|^POSTGRES_PASSWORD=.*|POSTGRES_PASSWORD=${PG_PASS}|" \
      -e "s|^FFLOCORE_ADMIN_TOKEN=.*|FFLOCORE_ADMIN_TOKEN=${ADMIN_TOKEN}|" \
      -e "s|^FFLOCORE_UID=.*|FFLOCORE_UID=$(id -u)|" \
      -e "s|^FFLOCORE_GID=.*|FFLOCORE_GID=$(id -g)|" \
      .env.example > .env
  chmod 600 .env

  # 样板换过结构 / 键名改过时 sed 会静默不替换，留着 change-me-* 让网关拒启，报错还看不懂。
  # ★只校验这两个**已启用**的键★：样板里还有若干**被注释掉**的可选项（CH / MinIO / Cloudflare）
  # 同样写着 change-me，裸 `grep change-me` 会全数命中 → 每一次安装都被自己的护栏误杀。
  for k in POSTGRES_PASSWORD FFLOCORE_ADMIN_TOKEN FFLOCORE_UID FFLOCORE_GID; do
    # ★`|| v=""` 不能省★：键整个缺失时 grep 退 1，配上 `set -e -o pipefail` 会**在这行就终止脚本**，
    # 下面的 case 永远轮不到——于是既不报错也不删档，残缺的 .env 留在原地，而下次运行会把它
    # 当成「已有安装」跳过密钥生成。护栏本身反倒制造了它要防的那个坏状态（codex 复审抓到，已复现）。
    v=$(grep -m1 "^${k}=" .env | cut -d= -f2-) || v=""
    case "${v}" in
      ''|*change-me*|*example*|*placeholder*)
        rm -f .env
        die "生成 .env 失败：${k} 未被替换成真实口令。请联系供应方（包内 .env.example 与安装脚本不匹配）。"
        ;;
    esac
  done
  say "    已生成 .env（Postgres 口令 + Admin Token + 运行身份 $(id -u):$(id -g)，权限 600）✓"
  NEW_INSTALL=true
fi

# ── 步骤 3：空白配置 ──────────────────────────────────────────────
step "[3/6] 准备配置文件"

# ★这两个目录必须在起栈前就存在★：compose 把它们**整目录**挂进容器（控制台改配置是「同目录
# .tmp + rename」原子写，挂单个文件会 EBUSY / EACCES）。bind mount 源目录缺失时 docker 会代建，
# 且**建出来属于 root** —— 容器里的非 root 用户照样写不进去，等于白改。这里先建，属主即当前用户，
# 与 .env 里写死的 FFLOCORE_UID/GID 一致。
mkdir -p config secrets
# secrets/ 整目录进容器，里面是明文上游 key：目录本身也收紧到 700（只有属主可进）。
chmod 700 secrets
# 空文件即可：网关启动时发现为空会自动初始化，所有上游 API Key 部署后经控制台在线配置。
[ -f secrets/tenant-credentials.toml ] || touch secrets/tenant-credentials.toml
chmod 600 secrets/tenant-credentials.toml
if [ ! -f config/providers.toml ]; then
  cat > config/providers.toml << 'EOF'
# FFLOCore — 空白 Provider 配置
# 此文件在部署后通过控制台「添加模型」向导在线填充。
EOF
fi

# 另两份**控制台可写**的运行期配置。都落 config/ 而非 secrets/：存的是槽名与价格，不是密钥。
# 这里先建而不是等网关自建，图三件事：属主即当前用户（= .env 里的 FFLOCORE_UID/GID，容器按这个身份跑）；
# 客户 tar 解开就能看见有哪些东西可配；目录真要是不可写，报错停在安装期，好过起栈后在控制台上撞 500。
# 已存在则一律不动（升级路径：绝不覆盖客户已经配好的池和价表）。
if [ ! -f config/credential-rotation.toml ]; then
  cat > config/credential-rotation.toml << 'EOF'
# FFLOCore — 凭证轮换池（同一家多把 Key 逐请求轮询 = 负载均衡）
# 经控制台「凭证」页编辑，改完即时生效、无需重启网关。
# 键 = 池 base（provider 条目 `dynamic::<base>` 引用的那个槽），值 = 轮询成员槽表（须 >= 2 个）。
# 例：sensenova_api_key = ["sensenova_api_key", "sensenova2_api_key"]
# 注意：这里写的是**槽名**，不是 API Key 本身——真实 Key 经控制台填入 secrets/tenant-credentials.toml。

[rotation]
EOF
fi
if [ ! -f config/model-library-overlay.toml ]; then
  cat > config/model-library-overlay.toml << 'EOF'
# FFLOCore — 模型库 overlay（控制台「模型库」页改价 / 改 context window / 改能力后写在这里）
# 叠加在镜像内置价表之上；留空 = 全部沿用内置值。请经控制台修改（手改需重启网关才生效）。
# 改动前的旧版快照存于 model-library-overlay.toml.history/（留最近 20 版，控制台可一键回滚）。
EOF
fi
# 不设 600：三份都非密钥，且过紧的权限在 Linux 宿主上只会给容器读写添堵。
say "    config/（providers、credential-rotation、model-library-overlay）与 secrets/tenant-credentials.toml 就绪 ✓"

# ── 步骤 4：导入预编译镜像 ────────────────────────────────────────
step "[4/6] 导入预编译 Docker 镜像"

# 双架构包按本机架构挑 tar；单架构包只有一个。
ARCH=$(uname -m)
case "$ARCH" in
  x86_64|amd64) ARCH_TAR="fflocore-gateway-amd64.tar" ;;
  arm64|aarch64) ARCH_TAR="fflocore-gateway-arm64.tar" ;;
  *) ARCH_TAR="" ;;
esac

if [ -n "$ARCH_TAR" ] && [ -f "$ARCH_TAR" ]; then
  IMAGE_TAR="$ARCH_TAR"
elif [ -f fflocore-gateway.tar ]; then
  IMAGE_TAR="fflocore-gateway.tar"
else
  die "包内找不到镜像 tar（期望 fflocore-gateway.tar 或 fflocore-gateway-${ARCH}.tar）。部署包不完整。"
fi

say "    载入 ${IMAGE_TAR}（约 1-2 分钟）..."
docker load -i "$IMAGE_TAR"
# 包内 compose 引用 :latest —— tar 里已带这个 tag（见 pack.sh），此处兜底确认。
docker image inspect fflocore-gateway:latest >/dev/null 2>&1 \
  || die "镜像已载入但没有 fflocore-gateway:latest 标签，compose 起不来。请向供应方索取新包。"
say "    镜像 fflocore-gateway:latest 就绪 ✓"

# ── 步骤 5：启动 ─────────────────────────────────────────────────
step "[5/6] 启动服务（gateway + postgres + redis）"

# 不带 --env-file：compose 自动读同目录 .env，且 compose 文件里已显式钉了 name/卷名，
# 项目身份不随目录名漂移。首次启动网关会自动建表迁移。
docker compose up -d --remove-orphans

# ── 步骤 6：验证 ─────────────────────────────────────────────────
step "[6/6] 验证安装"

say "    等待网关就绪（最多 ${HEALTH_TIMEOUT}s，首次含数据库迁移）..."
ELAPSED=0
until curl -fsS --max-time 5 "${GATEWAY_URL}/healthz" >/dev/null 2>&1; do
  if [ "$ELAPSED" -ge "$HEALTH_TIMEOUT" ]; then
    say ""
    say "    最近日志："
    docker compose logs --tail 30 gateway || true
    die "网关在 ${HEALTH_TIMEOUT}s 内未就绪。上面是 gateway 日志；排查后可重跑本脚本（幂等）。"
  fi
  sleep 5
  ELAPSED=$((ELAPSED + 5))
done
say "    /healthz 200 ✓（耗时 ${ELAPSED}s）"

if curl -fsS --max-time 10 "${GATEWAY_URL}/readyz" 2>/dev/null | grep -q 'applied'; then
  say "    /readyz 数据库迁移 applied ✓"
else
  say "    ⚠ /readyz 未报告 db_migrations=applied —— 服务能起但依赖可能未全绿，"
  say "      跑 docker compose logs gateway 看详情。"
fi

docker compose ps

say ""
say "╔══════════════════════════════════════════╗"
say "║  安装完成 ✓                               ║"
say "╚══════════════════════════════════════════╝"
say ""
say "  控制台:   ${GATEWAY_URL}"
say "  局域网:   http://<本机IP>:9999   （其他设备访问；连不上先查 Mac 防火墙）"
say ""
if [ "$NEW_INSTALL" = true ]; then
  say "  超管 Token（控制台登录用，只此一次显示，请立即存进密码管理器）："
  say ""
  say "      $(grep -m1 '^FFLOCORE_ADMIN_TOKEN=' .env | cut -d= -f2-)"
  say ""
  say "  它也保存在本目录的 .env 里（权限 600）。丢了可从该文件再取。"
else
  say "  超管 Token 沿用原 .env，未变更。"
fi
say ""
say "  下一步：浏览器打开 ${GATEWAY_URL}，按 docs/deployment-lan-mac.md"
say "         「第二部分：现场配置」逐步接入上游 key、组织架构与预算。"
say ""
say "  常用命令（均在本目录执行）："
say "    docker compose ps                  # 看状态"
say "    docker compose logs -f gateway     # 跟日志"
say "    docker compose down                # 停栈（不删数据）"
say ""
