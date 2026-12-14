import { useCallback, useEffect, useRef, useState } from "react";
import {
  GatewayError,
  deleteCredential,
  getLiveModels,
  listCredentials,
  putCredentialRotation,
  removeProvider,
  setCredential,
} from "../api/client";
import type { Settings } from "../api/settings";
import type {
  LiveModelEntry,
  LiveModelProvider,
  LiveModelsResponse,
  RotationPoolView,
} from "../api/types";
import { Badge, Card, Combobox, ErrorBox, Field, Spinner } from "../components/ui";

/** 常用凭证槽预设（当前已接入供应商的槽名,约定 <provider>_api_key;手动设置输入框 datalist 提示用,仿 Playground DEFAULT_MODEL）。 */
const DEFAULT_SLOTS = [
  "deepseek_api_key",
  "mimo_api_key",
  "nvidia_api_key",
  "sensenova_api_key",
];

/** 别名 → **它真正代表的那个模型**。目录里同一个模型会以多个条目出现，计数必须先折干净：
 *
 *  ① 协议原生变体 `base#token` → 折回 `base`（内部名，客户端调的是基名）。
 *  ② **虚拟别名**（`claude-*` 这类「假模型」：为兼容 CC 客户端起的名，主 provider 的上游模型名 ≠ 别名，
 *     如 `claude-opus-5` → 商汤 `glm-5.2`）→ 折回上游真名。判据取自配置实际声明的 `upstream_model`，
 *     不按名字前缀猜——用户随时可以起别的别名，而「别名 ≠ 上游名」是本仓既有的虚拟别名语义
 *     （见后端 `upstream_model_map` / 别名继承上游价）。
 *  ③ 上游名带厂商前缀（NIM 式 `deepseek-ai/deepseek-v4-flash-0731`）只取尾段再比：它是同一个模型的
 *     同名 SKU，不是别名。
 *
 *  折不动（目录里查无此别名）时原样返回，宁可多算一个也不凭空抹掉。 */
function realModelOf(alias: string, cat: ModelCatalog): string {
  const hash = alias.indexOf("#");
  const base = hash < 0 ? alias : alias.slice(0, hash);
  const m = cat.byAlias.get(base);
  if (!m || m.providers.length === 0) return base;
  // 逐条线路各自归一后取交集：只有**整条链都指向同一个上游真名**时才敢说「这个别名就是那个模型」。
  // 链上各条指向不同上游（如 deepseek-v4-flash-0731：主 NIM 是同名 SKU、回退商汤用的是基名
  // deepseek-v4-flash）⇒ 它不是谁的马甲、就是一个独立的可调模型，保留别名本身。
  // 反例警示（codex 复审建议按"持有该槽的那条线路"归一，此处**刻意不采纳**）：那样会把 -0731 的商汤
  // 那条算成 deepseek-v4-flash，于是「删这把 key 影响谁」的清单里 -0731 整个消失——本列的用途正是
  // 告知影响面，宁可多列一个真实可调模型，也不能把一个会被殃及的模型折没。
  const ids = new Set(m.providers.map((p) => upstreamIdentity(base, p.upstream_model)));
  if (ids.size !== 1) return base;
  const id = [...ids][0];
  if (id === base) return base;
  // 折回上游真名后再对齐目录里的**直呼名**：同一个上游 ID（如 `deepseek-ai/deepseek-v4-flash-0731`）
  // 被模型自己引用时归一成基名、被别名引用时留完整 ID，同一个模型就会算两次（codex 复审 P2）。
  // `directName` 只在该上游 ID 唯一对应一个直呼模型时才给答案，碰撞时返回 undefined 保守不折。
  return cat.directName.get(id) ?? id;
}

/** 目录索引：别名 → 条目；以及**上游 ID → 直呼它的那个模型别名**（唯一对应时才收录）。
 *  「直呼」= 该条目自己某条线路的上游名归一后就等于它的别名（即它不是别人的马甲）。两个不同别名
 *  直呼同一个上游 ID ⇒ 等价性未知（同 discovery compiler 对尾段碰撞的处置），整条剔除、不参与归一。 */
interface ModelCatalog {
  byAlias: Map<string, LiveModelEntry>;
  directName: Map<string, string>;
}

function buildModelCatalog(models: LiveModelEntry[]): ModelCatalog {
  const byAlias = new Map(models.map((m) => [m.alias, m]));
  const claims = new Map<string, Set<string>>();
  for (const m of models) {
    for (const p of m.providers) {
      if (upstreamIdentity(m.alias, p.upstream_model) !== m.alias) continue; // 这条线路说明它是别人的马甲
      const set = claims.get(p.upstream_model) ?? new Set<string>();
      set.add(m.alias);
      claims.set(p.upstream_model, set);
    }
  }
  const directName = new Map<string, string>();
  for (const [upstream, aliases] of claims) {
    if (aliases.size === 1) directName.set(upstream, [...aliases][0]);
  }
  return { byAlias, directName };
}

/** 单条线路的归一：上游名 == 别名（或**剥掉厂商前缀后正好**等于别名）⇒ 就是这个模型自己；否则是它代表的上游真名。
 *  只在剥完正好相等时才认前缀：`a/dup-model` 与 `b/dup-model` 一律剥成 `dup-model` 会把两个不同模型
 *  合并掉——discovery compiler 对这种尾段碰撞刻意保留完整 ID（`chat_alias_falls_back_to_full_id_on_collision`），
 *  等价性未知就不该在展示层替它拍板（codex 复审 P2）。 */
function upstreamIdentity(base: string, upstream: string): string {
  if (!upstream || upstream === base) return base;
  return upstream.split("/").pop() === base ? base : upstream;
}

/** 一个凭证槽的聚合视图：被哪些已接入 provider / 模型引用 + 凭证库是否已存 key。 */
interface SlotRowData {
  slot: string;
  /** 引用该槽的 provider 名（去重排序）；空 = 已存但无已接入模型引用（孤儿槽）。 */
  providers: string[];
  /** 引用该槽的模型别名（去重排序，含虚拟别名与 `#` 变体）；删 Key 时这批**条目**会被级联删除。 */
  models: string[];
  /** 上面那批条目**折干净后的真实模型**（见 [`realModelOf`]）：虚拟别名折回上游真名、变体折回基名。
   *  「引用模型」列显示的是它——`claude-opus-5` 与 `glm-5.2` 是同一个模型的两个入口，不该算两个。 */
  realModels: string[];
  /** 「本槽这条线路发出去的上游模型名 ≠ 该模型自身的名字」时的提示行（如 `deepseek-v4-flash-0731`
   *  的商汤回退线路发的是 `deepseek-v4-flash`）。只进 tooltip、不改计数：那仍是一个**会被这把 key
   *  影响的独立可调模型**，按上游 SKU 名折进别人会让它从影响面清单里消失。 */
  upstreamNotes: string[];
  /** 凭证库是否已存该槽的 key。 */
  configured: boolean;
  /** 该槽所属凭证轮换池的 base（`成员 slot → base`）；有值 = 轮换成员(运行时在用、禁删)。 */
  rotationBase?: string;
}

/** 由「已接入模型(活配置)真实声明的 dynamic 槽」∪「凭证库已存槽」聚合出待管理槽列表。
 *  槽名一律取自配置实际声明、不靠预设猜 —— 官方 / 非常规种子(如 xyminimax) / 向导新加，都显示其真实要的槽。 */
function buildSlotRows(
  live: LiveModelsResponse | null,
  savedSlots: string[],
  rotation: Record<string, string>,
): SlotRowData[] {
  // `lines`：该槽上每条线路发出去的上游模型名（键 = `别名\n上游名`，去重）——供 tooltip 提示
  // 「这条线路的上游 SKU 名与模型自身不同」（如 -0731 的商汤回退发的是 deepseek-v4-flash）。
  const usage = new Map<
    string,
    { providers: Set<string>; models: Set<string>; lines: Set<string> }
  >();
  for (const m of live?.models ?? []) {
    // 基名那条 chat 链 + 各原生协议变体(`base#anthropic`)自己的链——**变体链必须算进来**：多账号
    // 往往整条挂在变体上，漏算会让那些槽显示成「未被引用」，而后端删 Key 时按活配置原始表键扫描，
    // 照样会把它们级联删掉(页面说没人用、点下去却删掉一批模型)。
    const chains: Array<{ alias: string; providers: LiveModelProvider[] }> = [
      { alias: m.alias, providers: m.providers },
      ...(m.native_variants ?? []).map((v) => ({ alias: v.alias, providers: v.providers })),
    ];
    for (const chain of chains) {
      for (const p of chain.providers) {
        if (!p.api_key_slot) continue;
        let e = usage.get(p.api_key_slot);
        if (!e) {
          e = { providers: new Set(), models: new Set(), lines: new Set() };
          usage.set(p.api_key_slot, e);
        }
        e.providers.add(p.name);
        e.models.add(chain.alias);
        e.lines.add(`${chain.alias}\n${p.upstream_model}`);
      }
    }
  }
  const saved = new Set(savedSlots);
  const catalog = buildModelCatalog(live?.models ?? []);
  const allSlots = new Set<string>([...usage.keys(), ...savedSlots]);
  const rows: SlotRowData[] = [...allSlots].map((slot) => {
    const e = usage.get(slot);
    const aliases = e ? [...e.models].sort((a, b) => a.localeCompare(b)) : [];
    const real = new Set(aliases.map((a) => realModelOf(a, catalog)));
    // 本槽某条线路发出去的上游名 ≠ 它所属模型的名字 → 记一行提示（不影响计数，理由见字段注释）。
    const notes = [...(e?.lines ?? [])]
      .map((l) => l.split("\n") as [string, string])
      .filter(([alias, upstream]) => upstream && upstream !== realModelOf(alias, catalog))
      .map(([alias, upstream]) => `${alias} 经本槽发出的上游名是 ${upstream}`)
      .sort((a, b) => a.localeCompare(b));
    return {
      slot,
      providers: e ? [...e.providers].sort((a, b) => a.localeCompare(b)) : [],
      models: aliases,
      realModels: [...real].sort((a, b) => a.localeCompare(b)),
      upstreamNotes: notes,
      configured: saved.has(slot),
      rotationBase: rotation[slot],
    };
  });
  // 待填(被引用但未存)优先 → 已配置；组内按槽名。
  rows.sort((a, b) => {
    const at = a.configured ? 1 : 0;
    const bt = b.configured ? 1 : 0;
    if (at !== bt) return at - bt;
    return a.slot.localeCompare(b.slot);
  });
  return rows;
}

export function CredentialsView({ settings }: { settings: Settings }) {
  const [writable, setWritable] = useState<boolean | null>(null);
  const [savedSlots, setSavedSlots] = useState<string[]>([]);
  const [savedRotation, setSavedRotation] = useState<Record<string, string>>({});
  const [savedPools, setSavedPools] = useState<RotationPoolView[]>([]);
  const [rotationWritable, setRotationWritable] = useState(false);
  const [rotationVersion, setRotationVersion] = useState("");
  const [note, setNote] = useState("");
  const [live, setLive] = useState<LiveModelsResponse | null>(null);
  const [liveErr, setLiveErr] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadErr, setLoadErr] = useState<string | null>(null);
  // 单调递增请求号：手动刷新(signal=undefined)并发时，只有最新一次的响应可写状态，防陈旧响应覆盖。
  const reqIdRef = useRef(0);

  const refresh = useCallback(
    (signal?: AbortSignal) => {
      if (!settings.adminToken) {
        setWritable(null);
        setSavedSlots([]);
        setLive(null);
        setLoadErr(null);
        setLiveErr(null);
        return;
      }
      const id = ++reqIdRef.current;
      const stale = () => signal?.aborted || id !== reqIdRef.current;
      setLoading(true);
      setLoadErr(null);
      // 凭证列表为主；已接入模型 best-effort（配置源不可用不该挡住凭证管理，只是少了「待填」标注）。
      const credP = listCredentials(settings, signal).then(
        (cred) => {
          if (stale()) return;
          setWritable(cred.writable);
          setSavedSlots(cred.slots);
          setSavedRotation(cred.rotation ?? {});
          setSavedPools(cred.rotation_pools ?? []);
          setRotationWritable(cred.rotation_writable ?? false);
          setRotationVersion(cred.rotation_version ?? "");
          setNote(cred.note);
        },
        (e) => {
          if (!stale()) setLoadErr(e instanceof Error ? e.message : String(e));
        },
      );
      const liveP = getLiveModels(settings, signal).then(
        (lm) => {
          if (stale()) return;
          setLive(lm);
          setLiveErr(null);
        },
        (e) => {
          if (!stale()) {
            setLive(null);
            setLiveErr(e instanceof Error ? e.message : String(e));
          }
        },
      );
      void Promise.all([credP, liveP]).finally(() => {
        if (!stale()) setLoading(false);
      });
    },
    [settings],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    refresh(ctrl.signal);
    return () => ctrl.abort();
  }, [refresh]);

  const rows = buildSlotRows(live, savedSlots, savedRotation);
  const todo = rows.filter((r) => !r.configured && r.providers.length > 0).length;

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>供应商 API KEY</h1>
          <p className="view-sub">
            <strong>按已接入供应商编辑</strong>：下表列出你已接入模型实际声明要的凭证槽（槽名直接取自活配置、
            <strong>无需手填</strong>），逐条填 / 改上游真 Key 即可。<strong>全局共享</strong>——网关持每家一把上游真 Key、
            全体组织共用，用量 / 限流 / 预算仍按各自密钥归因；配置文件<strong>零明文</strong>，Key 只落服务端 secret
            后端、永不回显。
          </p>
        </div>
      </header>

      {!settings.adminToken ? (
        <Card title="需要 Admin Token">
          <p className="note note-warn">
            供应商 API KEY 由<strong>运维 / 超管</strong>维护。请先到「设置」填好 <strong>Admin Token</strong> 再回来管理。
          </p>
        </Card>
      ) : (
        <>
          {writable === false && (
            <Card title="当前不可落盘">
              <p className="note note-warn">
                网关未配置可落盘凭证后端（<code>FFLOCORE_TENANT_CREDENTIALS</code> 文件路径）。此时无法经控制台写入；
                请改用环境变量（<code>&lt;PROVIDER&gt;_API_KEY</code>）或 Vault 带外配置，或给网关设置{" "}
                <code>FFLOCORE_TENANT_CREDENTIALS</code> 后重启再来。
              </p>
            </Card>
          )}

          <Card
            title="供应商凭证槽"
            subtitle={
              live
                ? todo > 0
                  ? `${todo} 个已接入供应商待填 Key · 槽名取自活配置`
                  : "槽名取自活配置（已接入模型实际声明）"
                : "凭证库已存槽（已接入模型列表暂不可用）"
            }
            actions={
              <button className="btn btn-ghost btn-sm" type="button" onClick={() => refresh()}>
                ↻ 刷新
              </button>
            }
          >
            {loadErr && <ErrorBox>{loadErr}</ErrorBox>}
            {liveErr && (
              <p className="note note-warn">
                已接入模型列表读取失败（{liveErr}）——仅能列出凭证库已存的槽；待填槽需修复活配置源后再现。
              </p>
            )}
            {loading && rows.length === 0 ? (
              <Spinner label="加载中…" />
            ) : rows.length === 0 ? (
              <p className="muted">
                还没有可管理的凭证槽。到「添加模型」接入一个供应商后，这里会自动列出它要的凭证槽供你填 Key。
              </p>
            ) : (
              <div className="table-wrap">
                <table className="table">
                  <thead>
                    <tr>
                      <th>供应商 (provider)</th>
                      <th>凭证槽 (slot)</th>
                      <th className="num">引用模型</th>
                      <th style={{ width: 90 }}>状态</th>
                      <th style={{ width: 230 }}>操作</th>
                    </tr>
                  </thead>
                  <tbody>
                    {rows.map((row) => (
                      <SlotRow
                        key={row.slot}
                        row={row}
                        settings={settings}
                        disabled={writable === false}
                        onChanged={refresh}
                      />
                    ))}
                  </tbody>
                </table>
              </div>
            )}
            {note && <p className="note">{note}</p>}
          </Card>

          <RotationPoolsCard
            settings={settings}
            rows={rows}
            savedPools={savedPools}
            savedVersion={rotationVersion}
            writable={rotationWritable}
            onChanged={refresh}
          />

          <AdvancedManualCard settings={settings} disabled={writable === false} onSaved={refresh} />
        </>
      )}
    </div>
  );
}

/** 单个凭证槽行：内联填 / 改 Key（保存后即清空密钥输入、不留 DOM）+ 删除（已配置时）。 */
function SlotRow({
  row,
  settings,
  disabled,
  onChanged,
}: {
  row: SlotRowData;
  settings: Settings;
  disabled: boolean;
  onChanged: () => void;
}) {
  // 展示口径算一次给全行复用（计数列 + 三处删除告知文案，口径必须一致）：
  // 「模型」= 折干净后的真实模型数；「条目」= 活配置里实际引用它的别名条目数（含虚拟别名与变体链），
  // 后者才是删 Key 时服务端会动的那批，两个数都要摆出来、别只报一个。
  const modelCount = row.realModels.length;
  const entryCount = row.models.length;
  const [editing, setEditing] = useState(false);
  const [secret, setSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [confirmingDelete, setConfirmingDelete] = useState(false);
  // 后端拒绝「不级联删」时的服务端真值：原话 + 它在活配置里实际查到的引用模型清单。
  // 摆给用户看，用户确认后带 cascade **并原样回带这批别名**重发（服务端据此校验展示的与要删的是同一批）。
  const [serverRefusal, setServerRefusal] = useState<{
    message: string;
    /** 确认令牌，恒非空——拿不到令牌就不进二次确认（见 remove 的 catch）。 */
    version: string;
    /** 其中会被整个删除的模型（其余只是少一条 failover 路）。 */
    toDelete: string[] | null;
  } | null>(null);
  // 待填行可「移除供应商」：从引用它的模型里删该 provider（空模型一并删），区别于删凭证。
  const [confirmingRemove, setConfirmingRemove] = useState(false);

  async function save() {
    if (!secret) return;
    setBusy(true);
    setError(null);
    try {
      await setCredential(settings, row.slot, secret);
      setSecret(""); // 存完即清空，不留在内存 / DOM
      setEditing(false);
      onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  // 删 Key 两段式：先不带 cascade 发一次——孤儿槽直接删掉；若后端在活配置里查到还有模型引用它，
  // 会带 `credential_in_use` 回 409 并列出**它实际要删的那批模型**，我们把这份服务端真值摆出来
  // 让用户再确认，确认后才带 cascade 重发。不一上来就级联，是因为本页的引用数是前端自己算的：
  // 活配置读不到时全空、与服务端扫描之间还隔着一个时间差——照它决定删多少，会出现「页面写着未被
  // 引用的孤儿凭证、点下去却静默删掉一批模型」（codex 复核 P1）。
  //（原生协议变体链曾整条不计入本页引用数，是同一个坑最大的一块；现已算进 `buildSlotRows`。）
  async function remove(cascade: boolean) {
    setBusy(true);
    setError(null);
    try {
      // 级联时把上一步 409 给的引用集指纹原样回带：服务端在配置锁内重算指纹，与之不符会再拒一次
      // ——两次请求之间若有人动了引用该槽的模型，不会被顺带无声删掉（codex 二审 P1 / 四审 P2）。
      await deleteCredential(settings, row.slot, cascade, serverRefusal?.version);
      setConfirmingDelete(false);
      setServerRefusal(null);
    } catch (e) {
      // 引用集变化时后端同样回 credential_in_use（带新清单）→ 刷新确认框、让用户按新集合再确认。
      // 必须拿到确认令牌才进二次确认：没有令牌就确认，等于不带 expected_version 直接级联——
      // 那正是服务端「说不出后果」的情形，绝不能让确认按钮可点（codex 复核 P2 的前端一侧）。
      if (e instanceof GatewayError && e.code === "credential_in_use" && e.referenceVersion) {
        setServerRefusal({
          message: e.message,
          version: e.referenceVersion,
          toDelete: e.detailModelsToDelete ?? null,
        });
      } else {
        setError(e instanceof Error ? e.message : String(e));
        setConfirmingDelete(false);
        setServerRefusal(null);
      }
    } finally {
      // 无论成败都刷新：级联可能已删掉模型而删凭证那步失败，UI 停在旧快照会误导（codex 复核 P2）。
      onChanged();
      setBusy(false);
    }
  }

  // 移除该槽对应的供应商（通常一个；多个则逐个移除）：从所有引用它的模型剔除该 provider，空模型一并删。
  // 多 provider 时用 allSettled 收集，**无论成败都 onChanged() 刷新**（避免服务端部分应用而 UI 停在旧快照）。
  async function removeProviders() {
    setBusy(true);
    setError(null);
    try {
      const results = await Promise.allSettled(
        row.providers.map((p) => removeProvider(settings, p)),
      );
      const failed = results
        .map((r, i) => (r.status === "rejected" ? row.providers[i] : null))
        .filter((p): p is string => p !== null);
      setConfirmingRemove(false);
      if (failed.length > 0) {
        setError(`部分供应商移除失败（${failed.join("、")}），列表已刷新，请重试。`);
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setConfirmingRemove(false);
    } finally {
      onChanged(); // 无论成功 / 部分失败都刷新，列表回到服务端真实态
      setBusy(false);
    }
  }

  return (
    <tr>
      <td>
        {/* 轮换标记与 provider chips **并存**：一个槽既可被模型链直接引用、又同时是轮换池成员
            （二选一渲染会让「有引用」把轮换标记顶掉，池看着像没生效——实际是页面没说）。 */}
        <span className="chips">
          {row.providers.map((p) => (
            <span key={p} className="chip mono">
              {p}
            </span>
          ))}
          {row.rotationBase && (
            <span
              className="chip chip-cap mono"
              title={
                row.rotationBase === row.slot
                  ? `凭证轮换池的**基槽**：模型 provider 条目引用的就是它，运行时其值被逐请求轮换成池内某成员的 key。禁止删除（删掉整池瘫）。`
                  : `凭证轮换池成员：运行时轮换覆写基槽 ${row.rotationBase} 在用。禁止删除（删掉该池少一把 key）。`
              }
            >
              {row.rotationBase === row.slot ? "轮换基槽" : `轮换成员 → ${row.rotationBase}`}
            </span>
          )}
          {row.providers.length === 0 && !row.rotationBase && (
            <span className="muted" title="凭证库已存，但当前无已接入模型引用它">
              未被引用
            </span>
          )}
        </span>
      </td>
      <td className="mono">{row.slot}</td>
      <td className="num mono">
        {entryCount === 0 ? (
          <span className="muted">—</span>
        ) : (
          <span
            title={
              `真实模型（${modelCount}）：${row.realModels.join("、")}` +
              `\n经这些目录条目引用（${entryCount}）：${row.models.join("、")}` +
              `\n条目数更多是因为同一个模型可能有多个入口：虚拟别名（如 claude-* 为兼容客户端起的名）` +
              `与协议原生变体（\`#anthropic\`）都各占一条，但它们指的是同一个模型。` +
              (row.upstreamNotes.length > 0
                ? `\n注意（同一模型在不同上游的 SKU 名不同）：${row.upstreamNotes.join("；")}`
                : "")
            }
          >
            {modelCount}
            {entryCount !== modelCount && (
              <span className="muted" style={{ fontSize: 11 }}>
                {" "}
                ({entryCount} 条目)
              </span>
            )}
          </span>
        )}
      </td>
      <td>{row.configured ? <Badge tone="ok">已配置</Badge> : <Badge tone="warn">待填</Badge>}</td>
      <td>
        {editing ? (
          <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
            <input
              className="input mono"
              type="password"
              placeholder="sk-…（上游 provider 真 Key）"
              value={secret}
              onChange={(e) => setSecret(e.target.value)}
              autoComplete="off"
              disabled={busy}
              autoFocus
            />
            <div style={{ display: "flex", gap: 6 }}>
              <button
                className="btn btn-primary btn-sm"
                type="button"
                onClick={save}
                disabled={busy || !secret}
              >
                {busy ? <Spinner label="保存中…" /> : "保存"}
              </button>
              <button
                className="btn btn-ghost btn-sm"
                type="button"
                onClick={() => {
                  setEditing(false);
                  setSecret("");
                  setError(null);
                }}
                disabled={busy}
              >
                取消
              </button>
            </div>
          </div>
        ) : confirmingDelete ? (
          <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
            {serverRefusal ? (
              // 第二段：后端已在活配置里查明真实引用清单（原话照登，含控制台看不见的变体表）。
              <span className="muted" style={{ fontSize: 12 }}>
                <strong>服务端核对：{serverRefusal.message}</strong>
                <br />
                {serverRefusal.toDelete && serverRefusal.toDelete.length === 0
                  ? "确认从上列模型移除这条供应商线路？它们都还有别的线路，仍可调用。"
                  : "确认移除？上列模型会摘掉这条线路，其中已无其他线路可走的会被删除、立即不可调用。"}
              </span>
            ) : (
              <span className="muted" style={{ fontSize: 12 }}>
                {entryCount > 0
                  ? `将删除此 Key，并从引用它的模型里摘掉这条供应商线路（本页显示 ${modelCount} 个模型、` +
                    `共 ${entryCount} 条目录条目——虚拟别名与原生变体各占一条：${row.models
                      .slice(0, 5)
                      .join("、")}${entryCount > 5 ? " 等" : ""}）。`
                  : "将删除此 Key。"}
                若服务端查到仍有模型引用它，会先列出受影响的模型、并标明其中哪些会因再无线路可走而被删除，再让你确认。
              </span>
            )}
            <div style={{ display: "flex", gap: 6 }}>
              <button
                className="btn btn-danger btn-sm"
                type="button"
                onClick={() => remove(serverRefusal !== null)}
                disabled={busy}
              >
                {busy ? "…" : serverRefusal ? "确认删 Key 并摘除该线路" : "确认删"}
              </button>
              <button
                className="btn btn-ghost btn-sm"
                type="button"
                onClick={() => {
                  setConfirmingDelete(false);
                  setServerRefusal(null);
                }}
                disabled={busy}
              >
                取消
              </button>
            </div>
          </div>
        ) : confirmingRemove ? (
          <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
            <span className="muted" style={{ fontSize: 12 }}>
              将从引用它的 {modelCount} 个模型
              {entryCount !== modelCount && `（共 ${entryCount} 条目录条目，含虚拟别名与原生变体链）`}
              移除供应商「{row.providers.join("、")}」，移除后无 provider 可路由的模型会一并删除。确认？
            </span>
            <div style={{ display: "flex", gap: 6 }}>
              <button
                className="btn btn-danger btn-sm"
                type="button"
                onClick={removeProviders}
                disabled={busy}
              >
                {busy ? <Spinner label="移除中…" /> : "确认移除"}
              </button>
              <button
                className="btn btn-ghost btn-sm"
                type="button"
                onClick={() => setConfirmingRemove(false)}
                disabled={busy}
              >
                取消
              </button>
            </div>
          </div>
        ) : (
          <div style={{ display: "flex", gap: 6 }}>
            <button
              className="btn btn-ghost btn-sm"
              type="button"
              onClick={() => {
                setEditing(true);
                setError(null);
              }}
              disabled={disabled}
            >
              {row.configured ? "更新 Key" : "填入 Key"}
            </button>
            {row.configured ? (
              row.rotationBase ? (
                <button
                  className="btn btn-ghost btn-sm"
                  type="button"
                  disabled
                  title={`此 Key 是凭证轮换池(基槽 ${row.rotationBase})成员,运行时在用,删除会静默打破轮换池。要调整轮换池请改 FFLOCORE_CREDENTIAL_ROTATION 后重启;换 key 用「更新 Key」(覆盖)。`}
                >
                  删除
                </button>
              ) : (
                <button
                  className="btn btn-ghost btn-sm"
                  type="button"
                  onClick={() => {
                    setConfirmingDelete(true);
                    setError(null);
                  }}
                  disabled={disabled}
                  title={
                    row.models.length > 0
                      ? `删除此 Key,并从引用它的 ${modelCount} 个模型（活配置里共 ${entryCount} 条目录条目,含虚拟别名与原生变体链）摘掉这条线路;只有再无线路可走的模型才会被删除。只换 key 请用「更新 Key」(覆盖)。`
                      : "本页未见模型引用它;删除前服务端会按活配置再核对一次实际引用,有引用会先列出让你确认"
                  }
                >
                  删除
                </button>
              )
            ) : (
              row.providers.length > 0 && (
                <button
                  className="btn btn-ghost btn-sm"
                  type="button"
                  title="从引用它的模型移除该供应商（移除后无 provider 的空模型一并删除）"
                  onClick={() => {
                    setConfirmingRemove(true);
                    setError(null);
                  }}
                  disabled={disabled}
                >
                  移除供应商
                </button>
              )
            )}
          </div>
        )}
        {error && <ErrorBox>{error}</ErrorBox>}
      </td>
    </tr>
  );
}

/** 池编辑草稿是否与服务端已存池等价（base 集合 + 每池成员**有序**表逐字相同；顺序即轮询序，不可忽略）。 */
function poolsEqual(a: RotationPoolView[], b: RotationPoolView[]): boolean {
  const norm = (ps: RotationPoolView[]) =>
    JSON.stringify(
      [...ps]
        .sort((x, y) => x.base.localeCompare(y.base))
        .map((p) => [p.base, p.members]),
    );
  return norm(a) === norm(b);
}

/**
 * 凭证轮换池编辑器（同 provider 多账号**负载均衡**）。
 *
 * 与模型的 provider 顺序（routing 链）是两套机制，页面必须讲清楚，否则运维会把 N 把 key 各挂一个
 * provider 条目塞进同一条链、以为那是均摊：
 * - **链** = 顺序 failover：链首吃全部流量，其余只在报错/超时后依次接力，永不均摊；
 * - **池** = 逐请求 round-robin：换的是 base 槽的**值**（哪把 key），候选条目一个不变。
 *
 * 因此池成员**不该**同时作为独立 provider 条目挂在同一条链上——那样轮到某成员时链上多个候选实持同一把
 * 物理 key，账号级 failover 退化成同账号重试。检测到这种重叠时下方会点名并给出摘除入口。
 */
function RotationPoolsCard({
  settings,
  rows,
  savedPools,
  savedVersion,
  writable,
  onChanged,
}: {
  settings: Settings;
  rows: SlotRowData[];
  savedPools: RotationPoolView[];
  /** 服务端当前池集的并发令牌;保存时回带,不符即 409(别人改过 → 提示刷新重编辑)。 */
  savedVersion: string;
  writable: boolean;
  onChanged: () => void;
}) {
  const [draft, setDraft] = useState<RotationPoolView[]>(savedPools);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [ok, setOk] = useState<string | null>(null);
  // 服务端池变了（本页保存 / 别处改 / 刷新）→ 重置草稿，避免拿旧草稿覆盖新真值。
  const savedKey = JSON.stringify(savedPools);
  const lastSavedKey = useRef(savedKey);
  useEffect(() => {
    if (lastSavedKey.current !== savedKey) {
      lastSavedKey.current = savedKey;
      setDraft(savedPools);
    }
  }, [savedKey, savedPools]);

  // 候选槽 = 表里的槽 ∪ 各池已有成员：手改过池文件、或成员槽既没 Key 又没被任何模型引用时，
  // 该成员不在 rows 里——只按 rows 渲染就成了「看得见警告、却点不掉那个成员」的死胡同（codex 复核 P2）。
  const allSlots = [
    ...new Set([...rows.map((r) => r.slot), ...savedPools.flatMap((p) => p.members)]),
  ].sort((a, b) => a.localeCompare(b));
  const configured = new Set(rows.filter((r) => r.configured).map((r) => r.slot));
  const dirty = !poolsEqual(draft, savedPools);
  // 前置拦住必然被后端 400 的草稿（空 base / 成员 <2），省一次「点了保存才知道不行」的往返。
  // 与后端校验是重复而非替代：后端那份才是权威（并发编辑、直连 API 都绕不过）。
  const invalid = draft.find((p) => !p.base || p.members.length < 2);

  async function save() {
    setBusy(true);
    setError(null);
    setOk(null);
    try {
      await putCredentialRotation(settings, draft, savedVersion);
      setOk(
        draft.length === 0
          ? "已清空全部轮换池（后续请求不再轮换）。"
          : `已保存 ${draft.length} 个轮换池，对后续请求即时生效（无需重启）。`,
      );
      onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  function updatePool(i: number, next: RotationPoolView) {
    setDraft((d) => d.map((p, idx) => (idx === i ? next : p)));
  }

  // 已被别的池占为 base 的槽：不能再当另一池的成员（base 会被逐请求覆写，互相引用行为随池序漂移；后端 400）。
  const basesOf = (except: number) =>
    new Set(draft.filter((_, i) => i !== except).map((p) => p.base));

  return (
    <Card
      title="凭证轮换池（多账号负载均衡）"
      subtitle={
        savedPools.length > 0
          ? `${savedPools.length} 个池 · 逐请求在池内 key 之间轮询`
          : "把同一家的多把 Key 编成一个池，逐请求轮换使用"
      }
    >
      <p className="note">
        <strong>池 ≠ 模型的 provider 顺序。</strong>模型页那条 provider 顺序是<strong>顺序 failover</strong>
        ——排头的吃掉全部流量，后面的只在它报错/超时后接力，<strong>永远不会均摊</strong>。要让同一家的 N
        把 Key 真正分担流量，就在这里编一个池：模型链上只留 <em>一个</em> provider 条目，运行时它用哪把 Key
        由池逐请求轮换决定。池成员不会出现在模型的 provider 顺序里。
      </p>

      {!writable ? (
        <p className="note note-warn">
          网关未配置 <code>FFLOCORE_CREDENTIAL_ROTATION_FILE</code>，轮换池当前来自只读的{" "}
          <code>FFLOCORE_CREDENTIAL_ROTATION</code> 环境变量，无法在此编辑。给网关设置该 env 指向一个池文件
          （不存在会自动创建）并重启后，本页即可直接增删池；届时请把 inline 的{" "}
          <code>FFLOCORE_CREDENTIAL_ROTATION</code> 从 env 删掉，避免两处并存。
          {savedPools.length > 0 && (
            <>
              <br />
              当前生效的池：
              {savedPools.map((p) => (
                <span key={p.base}>
                  {" "}
                  <code>
                    {p.base} ← {p.members.length} 把
                  </code>
                </span>
              ))}
            </>
          )}
        </p>
      ) : (
        <div className="form">
          {draft.length === 0 && (
            <p className="muted">还没有轮换池。点下方「＋ 新建池」把同一家的多把 Key 编进一个池。</p>
          )}
          {draft.map((pool, i) => (
            <PoolEditor
              key={i}
              pool={pool}
              rows={rows}
              allSlots={allSlots}
              configured={configured}
              forbiddenMembers={basesOf(i)}
              onChange={(next) => updatePool(i, next)}
              onRemove={() => setDraft((d) => d.filter((_, idx) => idx !== i))}
            />
          ))}
          <div className="form-actions">
            <button
              className="btn btn-ghost btn-sm"
              type="button"
              onClick={() =>
                setDraft((d) => {
                  // 新池默认拿一个还没被任何池占用的槽当 base，成员先放 base 自身（保存前须再挑 ≥1 把）。
                  const base = allSlots.find((s) => !d.some((p) => p.base === s)) ?? "";
                  return [...d, { base, members: base ? [base] : [] }];
                })
              }
              disabled={busy}
            >
              ＋ 新建池
            </button>
            <button
              className="btn btn-primary"
              type="button"
              onClick={save}
              disabled={busy || !dirty || invalid !== undefined}
              title={
                invalid
                  ? `池「${invalid.base || "未选基槽"}」还不完整：需要选定基槽且成员 ≥2 把`
                  : dirty
                    ? "写入池文件并热切运行时池（无需重启）"
                    : "没有改动"
              }
            >
              {busy ? <Spinner label="保存中…" /> : "保存轮换池"}
            </button>
            {dirty && (
              <button
                className="btn btn-ghost btn-sm"
                type="button"
                onClick={() => setDraft(savedPools)}
                disabled={busy}
              >
                放弃改动
              </button>
            )}
          </div>
          {error && <ErrorBox>{error}</ErrorBox>}
          {ok && <p className="note">✅ {ok}</p>}
        </div>
      )}

      <ChainOverlapWarning rows={rows} pools={savedPools} />
    </Card>
  );
}

/** 单个池的编辑行：选 base + 勾成员（点击顺序即轮询序）。 */
function PoolEditor({
  pool,
  rows,
  allSlots,
  configured,
  forbiddenMembers,
  onChange,
  onRemove,
}: {
  pool: RotationPoolView;
  rows: SlotRowData[];
  allSlots: string[];
  configured: Set<string>;
  forbiddenMembers: Set<string>;
  onChange: (next: RotationPoolView) => void;
  onRemove: () => void;
}) {
  const missingKey = pool.members.filter((m) => !configured.has(m));
  return (
    <div className="entry" style={{ display: "grid", gap: 8, padding: "10px 0" }}>
      <div style={{ display: "flex", gap: 10, alignItems: "flex-end", flexWrap: "wrap" }}>
        <Field
          label="基槽 (base)"
          hint="模型 provider 条目引用的那个槽；运行时它的值被换成池内某成员的 Key"
        >
          <select
            className="input mono"
            value={pool.base}
            onChange={(e) => {
              const base = e.target.value;
              // 换 base 时把新 base 自动纳入成员（否则这把 Key 反而不参与轮转，几乎总是误配）；
              // 旧 base 留作普通成员——它那把 Key 照样该参与轮转，静默摘掉只会让人以为自己点错了。
              onChange({
                base,
                members: pool.members.includes(base) ? pool.members : [base, ...pool.members],
              });
            }}
          >
            {!allSlots.includes(pool.base) && <option value={pool.base}>{pool.base || "（选一个槽）"}</option>}
            {allSlots.map((s) => (
              <option key={s} value={s}>
                {s}
              </option>
            ))}
          </select>
        </Field>
        <button className="btn btn-ghost btn-sm" type="button" onClick={onRemove}>
          删除此池
        </button>
      </div>
      <div>
        <span className="field-label">成员（点选，顺序即轮询序；需 ≥2 把）</span>
        <div className="chips" style={{ marginTop: 6 }}>
          {rows.map((r) => {
            const idx = pool.members.indexOf(r.slot);
            const picked = idx >= 0;
            const forbidden = forbiddenMembers.has(r.slot);
            return (
              <button
                key={r.slot}
                type="button"
                className={`chip chip-btn mono${picked ? " is-active chip-cap" : ""}`}
                disabled={forbidden && !picked}
                title={
                  forbidden
                    ? "该槽是另一个池的基槽，不能同时作本池成员（基槽会被逐请求覆写，互相引用行为不可复现）"
                    : r.configured
                      ? picked
                        ? `第 ${idx + 1} 位轮询`
                        : "点选加入本池"
                      : "该槽还没填 Key —— 加进池也不会参与轮转（运行时只轮在场的 Key）"
                }
                onClick={() =>
                  onChange({
                    ...pool,
                    members: picked
                      ? pool.members.filter((m) => m !== r.slot)
                      : [...pool.members, r.slot],
                  })
                }
              >
                {picked ? `${idx + 1}· ` : ""}
                {r.slot}
                {!r.configured && " ⚠"}
              </button>
            );
          })}
        </div>
        {pool.members.length > 0 && pool.members.length < 2 && (
          <p className="note note-warn">成员不足 2 把，无轮换意义——再选一把，或删掉此池。</p>
        )}
        {missingKey.length > 0 && (
          <p className="note note-warn">
            这些成员槽还没填 Key，运行时会被跳过（池按<strong>在场</strong>的 Key 轮换）：
            {missingKey.map((m) => (
              <code key={m}> {m}</code>
            ))}
          </p>
        )}
      </div>
    </div>
  );
}

/**
 * 池成员同时作为**独立 provider 条目**挂在模型链上时的告警。
 * 这不是显示瑕疵而是真隐患：轮换后链首条目实际持有的可能正是成员 X 的 Key，failover 到链上的 X 条目
 * 就是同一把 Key 重试，账号级容错白做；顺带还会让该模型变成多 provider、丢掉 served_by 计费归因。
 */
function ChainOverlapWarning({ rows, pools }: { rows: SlotRowData[]; pools: RotationPoolView[] }) {
  if (pools.length === 0) return null;
  const bases = new Set(pools.map((p) => p.base));
  const overlap = rows.filter(
    (r) => r.rotationBase && !bases.has(r.slot) && r.providers.length > 0,
  );
  if (overlap.length === 0) return null;
  return (
    <p className="note note-warn">
      <strong>这些池成员同时还挂在模型的 provider 顺序里：</strong>
      {overlap.map((r) => (
        <span key={r.slot}>
          {" "}
          <code>{r.slot}</code>（{r.providers.join("、")} → {r.models.join("、")}）
        </span>
      ))}
      <br />
      同一把 Key 既在池里轮换、又作独立候选挂在链上，会让账号级 failover 退化成<strong>同一把 Key 重试</strong>
      ，并且模型变成多 provider 后会丢掉按供应商的计费归因。建议在上表对应行点「移除供应商」，把这些条目从模型链上摘掉，
      只保留基槽那一条。
    </p>
  );
}

/** 兜底：手动按槽名设置（仅边缘场景需要：活配置源不可用、或为尚未接入的供应商预置槽）。常规请走上表逐行编辑。 */
function AdvancedManualCard({
  settings,
  disabled,
  onSaved,
}: {
  settings: Settings;
  disabled: boolean;
  onSaved: () => void;
}) {
  const [slot, setSlot] = useState("");
  const [secret, setSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [ok, setOk] = useState<string | null>(null);

  async function save() {
    const s = slot.trim();
    if (!s || !secret) return;
    setBusy(true);
    setError(null);
    setOk(null);
    try {
      const res = await setCredential(settings, s, secret);
      setOk(res.note);
      setSlot("");
      setSecret("");
      onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Card title="高级：手动按槽名设置">
      <details>
        <summary style={{ cursor: "pointer", color: "var(--text-dim)" }}>
          展开（仅边缘场景需要：活配置源不可用、或为尚未接入的供应商预置槽）
        </summary>
        <div className="form" style={{ marginTop: 10 }}>
          <div className="grid grid-2">
            <Field
              label="凭证槽 (slot)"
              hint="须与该 provider 配置的 dynamic::<slot> 一致，约定 <provider>_api_key"
            >
              <Combobox
                value={slot}
                onChange={setSlot}
                options={DEFAULT_SLOTS.map((s) => ({ value: s }))}
                placeholder="deepseek_api_key"
                disabled={disabled}
                mono
                ariaLabel="凭证槽 slot"
              />
            </Field>
            <Field label="上游真 Key" hint="厂商真实密钥；保存后仅存服务端、不回显">
              <input
                className="input mono"
                type="password"
                placeholder="sk-…"
                value={secret}
                onChange={(e) => setSecret(e.target.value)}
                autoComplete="off"
                disabled={disabled}
              />
            </Field>
          </div>
          <div className="form-actions">
            <button
              className="btn btn-primary"
              type="button"
              onClick={save}
              disabled={busy || disabled || !slot.trim() || !secret}
            >
              {busy ? <Spinner label="保存中…" /> : "保存凭证"}
            </button>
          </div>
          {error && <ErrorBox>{error}</ErrorBox>}
          {ok && (
            <p className="note" style={{ marginTop: 8 }}>
              ✅ {ok}
            </p>
          )}
        </div>
      </details>
    </Card>
  );
}
