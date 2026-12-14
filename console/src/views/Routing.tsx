import { useCallback, useEffect, useRef, useState } from "react";
import {
  appendConditionalRule,
  createRoutingPolicy,
  deleteConditionalRule,
  deleteSemanticCategory,
  getLiveModels,
  getOrgs,
  getRouting,
  setRoutingMode,
  setSemanticThreshold,
  updateConditionalRule,
  upsertSemanticCategory,
} from "../api/client";
import type { Settings } from "../api/settings";
import type {
  Condition,
  ConditionalRuleSummary,
  RoutingMode,
  RoutingStatusResponse,
  TenantOrgInfo,
} from "../api/types";
import { Badge, Card, Combobox, Empty, ErrorBox, Field, Spinner } from "../components/ui";
import { ConditionTree, WhenEditor, emptyWhen, validateWhen } from "./routingWhen";

const MODES: RoutingMode[] = ["off", "shadow", "live"];

/** 合法成本档位（与后端 CostTier / 校验一致）。 */
const TIERS = ["cheap", "strong", "unknown"] as const;

/** 成本档位的中文展示名（**仅 ROI 观测标签**,不影响路由目标；后端 CostTier 值仍是 cheap|strong|unknown 不变）。
 *  低价=降本主力(简单任务走便宜模型) · 深度=质量守卫(难任务钉强模型不降级) · 其他/自定义=ROI 中性或特殊路由
 *  (同档替换做负载均衡/避限流、合规定向、长上下文/多模态等特化能力——既非省也非升的兜底桶)。 */
const TIER_LABELS: Record<string, string> = {
  cheap: "低价",
  strong: "深度",
  unknown: "其他/自定义",
};

/** 组织展示名：保留值 `default` = 全局策略（覆盖所有未单独配置的组织）。 */
function orgLabel(org: string): string {
  return org === "default" ? "全局策略（default）" : org;
}

/** 类别编辑表单态（utterances 在 UI 里用换行串持有,保存时拆分;isNew 区分追加 vs 原地改）。 */
interface CatForm {
  name: string;
  utterances: string;
  target_model: string;
  tier: string;
  isNew: boolean;
}

/** 条件路由规则编辑表单态。index=null 为新增(append)；when 由递归编辑器直接持有（C：任意嵌套树皆可编辑）。 */
interface CondForm {
  index: number | null;
  name: string;
  target_model: string;
  when: Condition;
}

/** 新增规则的初始表单（默认单 tag 叶子）。 */
function newCondForm(): CondForm {
  return { index: null, name: "", target_model: "", when: emptyWhen() };
}

/** 新增规则的预置模板：用默认接入的低成本模型演示常见条件写法,点击即填、可自由改。
 *  when 用工厂函数:每次取全新树,防多次套用/编辑时共享引用互相污染。 */
interface CondTemplate {
  key: string;
  label: string;
  hint: string;
  name: string;
  target_model: string;
  when: () => Condition;
}

const COND_TEMPLATES: CondTemplate[] = [
  {
    key: "tag-cheap",
    label: "按任务标签降本",
    hint: "请求带 task=summarize 归因标签 → 走 deepseek-v4-flash(低成本)",
    name: "summarize-cheap",
    target_model: "deepseek-v4-flash",
    when: () => ({ type: "tag", key: "task", op: "eq", value: "summarize" }),
  },
  {
    key: "model-downgrade",
    label: "大模型请求降级",
    hint: "入口 model 以 gpt-4 开头 → 改写到 deepseek-v4-flash(商汤→英伟达回退链)",
    name: "gpt4-downgrade",
    target_model: "deepseek-v4-flash",
    when: () => ({ type: "model", op: "prefix", value: "gpt-4" }),
  },
  {
    key: "team-route",
    label: "按部门定向",
    hint: "research 部门的请求 → 固定走 deepseek-v4-flash",
    name: "research-flash",
    target_model: "deepseek-v4-flash",
    when: () => ({ type: "tenant", field: "team", value: "research" }),
  },
  {
    key: "nested-demo",
    label: "组合条件(嵌套示例)",
    hint: "翻译任务 且 非 legal 部门 → MiniMax;演示 $and 套 $not 的嵌套写法",
    name: "translate-non-legal",
    target_model: "Minimax-M3",
    when: () => ({
      type: "all",
      conditions: [
        { type: "tag", key: "task", op: "eq", value: "translate" },
        { type: "not", condition: { type: "tenant", field: "team", value: "legal" } },
      ],
    }),
  },
];

/** 编辑既有规则：when 直接交递归编辑器（C：任意嵌套树皆可编辑，无只读分支）。 */
function editCondForm(r: ConditionalRuleSummary): CondForm {
  return {
    index: r.index,
    name: r.name ?? "",
    target_model: r.target_model,
    when: r.when,
  };
}

/** 三态语义 + 展示色（live=生效绿 / shadow=观测蓝 / off=收敛灰）。 */
const MODE_META: Record<RoutingMode, { label: string; tone: "muted" | "info" | "ok"; desc: string }> = {
  off: { label: "关闭", tone: "muted", desc: "不路由,直连原模型(不降本)。" },
  shadow: {
    label: "影子",
    tone: "info",
    desc: "embed 算余弦、记录路由决策,但不真改写、不改计费——用于观测调参,无风险。",
  },
  live: { label: "生效", tone: "ok", desc: "过阈值即按目标模型改写路由,真实降本生效。" },
};

/** 当前模式徽标色;"none"（该 org 无策略行）= warn。 */
function modeTone(mode: string): "muted" | "info" | "ok" | "warn" {
  if (mode === "live") return "ok";
  if (mode === "shadow") return "info";
  if (mode === "off") return "muted";
  return "warn";
}

/** 语义档位徽标色（cheap=绿、strong=强调、其它=灰）。 */
function tierTone(tier: string): "ok" | "accent" | "muted" {
  if (tier === "cheap") return "ok";
  if (tier === "strong") return "accent";
  return "muted";
}

/** 实时降本路由「后台可开」:热切某组织的语义路由模式(off/shadow/live),免改文件免重启(operator+)。 */
export function RoutingView({ settings }: { settings: Settings }) {
  const [org, setOrg] = useState("default");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [data, setData] = useState<RoutingStatusResponse | null>(null);

  // 切模式(PUT)独立态,与查询(load)反馈互不串台;saving 记正在切到哪个 mode（按钮内联 spinner）。
  const [saving, setSaving] = useState<RoutingMode | null>(null);
  const [switchError, setSwitchError] = useState<string | null>(null);

  // 语义档编辑态（Option A）：阈值输入 + 类别表单 + 各操作 spinner + 编辑区错误（与切模式错误分开）。
  const [thresholdInput, setThresholdInput] = useState("");
  const [savingThreshold, setSavingThreshold] = useState(false);
  const [catForm, setCatForm] = useState<CatForm | null>(null);
  const [savingCat, setSavingCat] = useState(false);
  const [deletingCat, setDeletingCat] = useState<string | null>(null);
  const [editError, setEditError] = useState<string | null>(null);

  // 条件路由规则编辑态（B+）：规则表单 + 操作 spinner + 编辑区错误（与语义编辑错误分开）。
  const [condForm, setCondForm] = useState<CondForm | null>(null);
  const [savingCond, setSavingCond] = useState(false);
  const [deletingCond, setDeletingCond] = useState<number | null>(null);
  const [condError, setCondError] = useState<string | null>(null);

  // 新建策略行态（item 10a）：组织无策略行时一键创建（初始 off），免手改 TOML 重启。
  const [creating, setCreating] = useState(false);
  const [createError, setCreateError] = useState<string | null>(null);

  // org 下拉:列全部用户(GET /admin/orgs,operator+ 只读)供直接选,免手填;拉取失败/未配 token → 回退手填(fail-open)。
  const [orgList, setOrgList] = useState<TenantOrgInfo[]>([]);

  // 目标模型下拉:列已接入可路由模型(GET /admin/live-models 的 alias)供直接选;仍允许手填(别名/未列模型 fail-open)。
  const [modelList, setModelList] = useState<string[]>([]);

  // 查询(load)与切模式(switchMode)都写同一份 data——用同步 ref 串行化,防二者重叠时晚到的响应覆盖较新的(展示串台到错的 org)。
  // 用 ref 而非 busy/saving state:快速连点时 state 闭包陈旧不可靠,ref 同步即时(仿 App.tsx useConnection 的 tick 思路)。
  const inFlight = useRef(false);

  const loadOrgs = useCallback(
    (signal?: AbortSignal) => {
      if (!settings.adminToken) {
        setOrgList([]);
        return;
      }
      getOrgs(settings, signal)
        .then((res) => setOrgList(res.orgs))
        .catch(() => {
          if (signal?.aborted) return; // 卸载/重渲染触发的 abort 不是真错误;org 拉取失败仅静默回退手填
          setOrgList([]);
        });
    },
    [settings],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    loadOrgs(ctrl.signal);
    return () => ctrl.abort();
  }, [loadOrgs]);

  const loadModels = useCallback(
    (signal?: AbortSignal) => {
      if (!settings.adminToken) {
        setModelList([]);
        return;
      }
      getLiveModels(settings, signal)
        .then((res) => setModelList(res.models.map((m) => m.alias)))
        .catch(() => {
          if (signal?.aborted) return; // 卸载/重渲染 abort 非真错误;失败静默回退手填
          setModelList([]);
        });
    },
    [settings],
  );

  useEffect(() => {
    const ctrl = new AbortController();
    loadModels(ctrl.signal);
    return () => ctrl.abort();
  }, [loadModels]);

  const load = useCallback(
    (targetOrg: string, signal?: AbortSignal) => {
      const o = targetOrg.trim();
      if (!o) {
        setError("请填写组织 ID（org_id），或用保留值 default 指默认策略行。");
        return;
      }
      // 未配 token → 不发请求(顶部已显眼提示;否则 401/403 会再叠一条冗余报错)。与 loadOrgs 一致。
      if (!settings.adminToken) {
        setData(null);
        setError(null);
        return;
      }
      if (inFlight.current) return; // 有查询/切模式在飞 → 不重叠(防响应竞态)
      inFlight.current = true;
      setBusy(true);
      setError(null);
      setSwitchError(null);
      getRouting(settings, o, signal)
        .then((res) => setData(res))
        .catch((e: unknown) => {
          if (signal?.aborted) return;
          setData(null);
          setError(e instanceof Error ? e.message : String(e));
        })
        .finally(() => {
          inFlight.current = false;
          if (signal?.aborted) return;
          setBusy(false);
        });
    },
    [settings],
  );

  // 首次挂载自动查 default（多数租户走默认策略行,开箱即见现状）。
  useEffect(() => {
    const ctrl = new AbortController();
    load("default", ctrl.signal);
    return () => ctrl.abort();
  }, [load]);

  // 切模式作用于「当前展示的 org」(data.org_id),而非输入框值——避免改了输入框未查询时切错对象。
  async function switchMode(targetOrg: string, mode: RoutingMode) {
    if (inFlight.current) return; // 与查询/另一次切换串行,防响应竞态
    inFlight.current = true;
    setSaving(mode);
    setSwitchError(null);
    try {
      const res = await setRoutingMode(settings, targetOrg, mode);
      setData(res); // 后端回写热重建后的最新态（mode + 摘要）
    } catch (e) {
      setSwitchError(e instanceof Error ? e.message : String(e));
    } finally {
      inFlight.current = false;
      setSaving(null);
    }
  }

  // data 变化（查询/切模式/编辑回写）后同步阈值输入框,并清掉编辑表单/错误（换 org 不残留旧态）。
  useEffect(() => {
    setThresholdInput(data?.score_threshold != null ? String(data.score_threshold) : "");
    setCatForm(null);
    setEditError(null);
    setCondForm(null);
    setCondError(null);
  }, [data?.org_id, data?.score_threshold]);

  // 编辑共享骨架（语义/条件路由复用;与查询/切模式同走 inFlight 串行,防响应竞态;成功用后端回写刷新 data）。
  // setErr 指定本次错误落到哪个编辑区（语义/条件各自的错误框,互不串台）。
  async function runEdit(
    fn: () => Promise<RoutingStatusResponse>,
    setErr: (s: string | null) => void = setEditError,
  ): Promise<boolean> {
    if (inFlight.current) return false;
    inFlight.current = true;
    setErr(null);
    try {
      const res = await fn();
      setData(res);
      return true;
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
      return false;
    } finally {
      inFlight.current = false;
    }
  }

  // 为该 org 新建一条策略行（初始 off）；成功后 data.mode 变 off,「模式开关」区随即出现（可切 shadow/live、加规则）。
  async function createPolicy(targetOrg: string) {
    setCreating(true);
    await runEdit(() => createRoutingPolicy(settings, targetOrg, "off"), setCreateError);
    setCreating(false);
  }

  async function saveThreshold(targetOrg: string) {
    const t = Number(thresholdInput);
    if (!Number.isFinite(t) || !(t > 0 && t <= 1)) {
      setEditError("余弦阈值须为 0 < t <= 1 的数。");
      return;
    }
    setSavingThreshold(true);
    await runEdit(() => setSemanticThreshold(settings, targetOrg, t));
    setSavingThreshold(false);
  }

  async function saveCategory(targetOrg: string) {
    if (!catForm) return;
    const name = catForm.name.trim();
    const target = catForm.target_model.trim();
    const utterances = catForm.utterances
      .split("\n")
      .map((u) => u.trim())
      .filter(Boolean);
    if (!name) {
      setEditError("类别名不得为空。");
      return;
    }
    if (utterances.length === 0) {
      setEditError("至少填一条示例语句(话术)。");
      return;
    }
    if (!target) {
      setEditError("目标模型不得为空。");
      return;
    }
    setSavingCat(true);
    const ok = await runEdit(() =>
      upsertSemanticCategory(settings, targetOrg, name, {
        utterances,
        target_model: target,
        tier: catForm.tier,
      }),
    );
    setSavingCat(false);
    if (ok) setCatForm(null);
  }

  async function removeCategory(targetOrg: string, name: string) {
    setDeletingCat(name);
    await runEdit(() => deleteSemanticCategory(settings, targetOrg, name));
    setDeletingCat(null);
  }

  // 保存条件路由规则（新增=append / 既有=update;C：始终提交完整 when 树，任意嵌套）。
  async function saveConditional(targetOrg: string) {
    if (!condForm) return;
    const name = condForm.name.trim();
    const target = condForm.target_model.trim();
    if (!target) {
      setCondError("目标模型不得为空。");
      return;
    }
    const err = validateWhen(condForm.when);
    if (err) {
      setCondError(err);
      return;
    }
    const when = condForm.when;
    setSavingCond(true);
    const ok = await runEdit(() => {
      if (condForm.index === null) {
        return appendConditionalRule(settings, targetOrg, {
          name: name || null,
          target_model: target,
          when,
        });
      }
      // C：始终带 when 覆盖谓词（任意嵌套树）。仅改 name/target 的「保全原树字节」由后端 when 省略语义支持，
      // 但控制台编辑器持有完整树、提交即覆盖，不走省略分支。
      return updateConditionalRule(settings, targetOrg, condForm.index, {
        name: name || null,
        target_model: target,
        when,
      });
    }, setCondError);
    setSavingCond(false);
    if (ok) setCondForm(null);
  }

  async function removeConditional(targetOrg: string, idx: number) {
    setDeletingCond(idx);
    await runEdit(() => deleteConditionalRule(settings, targetOrg, idx), setCondError);
    setDeletingCond(null);
  }

  // 目标模型下拉候选（已接入可路由模型;空 = 未配 token/未接入 → Combobox 退化为纯手填）。
  const modelOptions = modelList.map((m) => ({ value: m, label: m }));

  const switchable = !!data?.configured && data.mode !== "none";
  // 语义档存在（有 [semantic] 块）才暴露语义编辑——后端不凭空建块（无块写语义会 409）。
  const hasSemantic = !!data && data.score_threshold != null;
  const busyEdit =
    savingThreshold ||
    savingCat ||
    deletingCat !== null ||
    savingCond ||
    deletingCond !== null;

  return (
    <div className="view">
      <header className="view-head">
        <div>
          <h1>路由优化 · 降本开关</h1>
          <p className="view-sub">
            热切某组织的语义降本路由模式(off / shadow / live),免改文件免重启。先 <strong>shadow</strong>{" "}
            观测 /metrics 的路由决策与命中分布,定稳阈值/话术后再切 <strong>live</strong> 真降本。
            条件路由规则(含任意嵌套 <code>$and/$or/$not</code> 谓词)、语义类别/话术/目标模型/余弦阈值
            均可在下方直接增改删(免改文件免重启)。
          </p>
        </div>
        <Badge tone="info">operator+</Badge>
      </header>

      {!settings.adminToken && (
        <ErrorBox>
          未配置 <strong>Admin Token</strong>。路由开关经控制面 admin bearer 门(≥operator),请到「设置」填入
          网关的 <code>FFLOCORE_ADMIN_TOKEN</code>。
        </ErrorBox>
      )}

      <Card
        title="选择组织"
        subtitle="全局策略(保留值 default) = 无 org_id 的默认策略行,覆盖所有未单独配置的组织;按组织覆盖则在下拉选其 org_id 或手填"
        actions={
          <button
            className="btn btn-ghost btn-sm"
            onClick={() => load(org)}
            disabled={busy || saving !== null}
          >
            {busy ? <Spinner label="查询中…" /> : "↻ 查询"}
          </button>
        }
      >
        <Field
          label="组织 ID（org_id）"
          hint={
            orgList.length > 0
              ? "从现有组织下拉选择,或填保留值 default"
              : "可填保留值 default,或直接手填 org_id"
          }
        >
          <Combobox
            value={org}
            onChange={setOrg}
            options={[
              { value: "default", label: "全局策略（default）" },
              ...orgList.map((o) => ({ value: o.id, label: o.name })),
            ]}
            placeholder="default"
            mono
            onEnter={() => load(org)}
            ariaLabel="组织 org_id"
          />
        </Field>
      </Card>

      {error && <ErrorBox>{error}</ErrorBox>}

      {data && !data.configured && (
        <Empty>
          网关未配置实时路由(<code>FFLOCORE_ROUTING_POLICIES</code>),实时降本路由未启用。 挂载路由策略文件(见{" "}
          <code>config/routing.toml</code> 示例)并重启网关后,即可在此热切模式。
        </Empty>
      )}

      {data && data.configured && data.mode === "none" && (
        <Card title="当前状态" subtitle={orgLabel(data.org_id)}>
          <Empty>
            该组织在路由策略中无对应策略行。点下方<strong>新建策略</strong>即可为本组织创建一条策略
            （初始 <code>off</code>，不路由）,之后在本页切 shadow/live、加条件/语义规则——免手改{" "}
            <code>FFLOCORE_ROUTING_POLICIES</code> 文件、免重启。
          </Empty>
          <div className="form-actions" style={{ marginTop: 12 }}>
            <button
              className="btn btn-primary"
              disabled={!settings.adminToken || busyEdit || creating}
              onClick={() => createPolicy(data.org_id)}
            >
              {creating ? <Spinner label="新建中…" /> : "为该组织新建策略"}
            </button>
          </div>
          {createError && (
            <div style={{ marginTop: 10 }}>
              <ErrorBox>{createError}</ErrorBox>
            </div>
          )}
        </Card>
      )}

      {data && switchable && (
        <>
          <Card
            title="模式开关"
            subtitle="点击切换;改 FFLOCORE_ROUTING_POLICIES + 热重建路由,失败自动回滚(旧路由仍服务)"
          >
            <div
              style={{
                display: "flex",
                alignItems: "center",
                gap: 10,
                flexWrap: "wrap",
                marginBottom: 12,
              }}
            >
              <span className="muted" style={{ fontSize: 13 }}>
                {data.org_id === "default" ? (
                  "全局策略"
                ) : (
                  <>
                    组织 <span className="mono">{data.org_id}</span>
                  </>
                )}{" "}
                当前模式
              </span>
              <Badge tone={modeTone(data.mode)}>
                {MODE_META[data.mode as RoutingMode]?.label ?? data.mode} · {data.mode}
              </Badge>
            </div>

            <div className="chips">
              {MODES.map((m) => {
                const active = data.mode === m;
                return (
                  <button
                    key={m}
                    className={`chip-btn ${active ? "is-active" : ""}`}
                    disabled={!settings.adminToken || active || saving !== null || busy}
                    title={MODE_META[m].desc}
                    onClick={() => switchMode(data.org_id, m)}
                  >
                    {saving === m ? <Spinner label="切换中…" /> : `${MODE_META[m].label} ${m}`}
                  </button>
                );
              })}
            </div>

            <div style={{ marginTop: 12, display: "grid", gap: 5 }}>
              {MODES.map((m) => (
                <div key={m} style={{ fontSize: 12 }}>
                  <Badge tone={MODE_META[m].tone}>{m}</Badge>{" "}
                  <span className="muted">{MODE_META[m].desc}</span>
                </div>
              ))}
            </div>

            {switchError && (
              <div style={{ marginTop: 10 }}>
                <ErrorBox>{switchError}</ErrorBox>
              </div>
            )}
          </Card>

          <Card
            title="条件路由规则"
            subtitle="按归因标签/模型名/组织维条件改写目标模型(首命中即定);递归编辑器可视化增改删任意嵌套谓词规则"
            actions={
              <button
                className="btn btn-ghost btn-sm"
                disabled={!settings.adminToken || busyEdit || condForm !== null}
                onClick={() => setCondForm(newCondForm())}
              >
                + 新增规则
              </button>
            }
          >
            {condError && !condForm && (
              <div style={{ marginBottom: 10 }}>
                <ErrorBox>{condError}</ErrorBox>
              </div>
            )}

            {condForm && (
              <div
                style={{
                  marginBottom: 12,
                  display: "grid",
                  gap: 8,
                  padding: 12,
                  border: "1px solid var(--line)",
                  borderRadius: 8,
                  background: "var(--panel)",
                }}
              >
                {condForm.index === null && (
                  <Field
                    label="模板"
                    hint="点一个填入示例(规则名/目标模型/条件全可改);目标模型用的是默认接入的低成本 provider"
                  >
                    <div className="chips">
                      {COND_TEMPLATES.map((t) => (
                        <button
                          key={t.key}
                          className="chip-btn"
                          title={t.hint}
                          disabled={busyEdit}
                          onClick={() =>
                            setCondForm({
                              index: null,
                              name: t.name,
                              target_model: t.target_model,
                              when: t.when(),
                            })
                          }
                        >
                          {t.label}
                        </button>
                      ))}
                    </div>
                  </Field>
                )}

                <div className="grid grid-2">
                  <Field
                    label="规则名(可选)"
                    hint="可观测命中标签;留空=匿名(回退目标模型名)"
                  >
                    <input
                      className="input mono"
                      value={condForm.name}
                      placeholder="legal-contract"
                      spellCheck={false}
                      autoComplete="off"
                      disabled={busyEdit}
                      onChange={(e) => setCondForm({ ...condForm, name: e.target.value })}
                    />
                  </Field>
                  <Field
                    label="目标模型"
                    hint="命中后改写到此 model;下拉选已接入模型,也可手填别名"
                  >
                    <Combobox
                      value={condForm.target_model}
                      onChange={(v) => setCondForm({ ...condForm, target_model: v })}
                      options={modelOptions}
                      placeholder="deepseek-v4-flash"
                      mono
                      disabled={busyEdit}
                      ariaLabel="条件规则目标模型"
                    />
                  </Field>
                </div>

                <Field
                  label="条件 (when)"
                  hint="选节点类型(标签/模型名/组织维 叶子，或 全部满足/任一满足/取反 分支),可任意嵌套"
                >
                  <WhenEditor
                    when={condForm.when}
                    disabled={busyEdit}
                    onChange={(w) => setCondForm({ ...condForm, when: w })}
                  />
                </Field>

                {condError && <ErrorBox>{condError}</ErrorBox>}

                <div style={{ display: "flex", gap: 8, justifyContent: "flex-end" }}>
                  <button
                    className="btn btn-ghost btn-sm"
                    disabled={busyEdit}
                    onClick={() => setCondForm(null)}
                  >
                    取消
                  </button>
                  <button
                    className="btn btn-sm"
                    disabled={!settings.adminToken || busyEdit}
                    onClick={() => saveConditional(data.org_id)}
                  >
                    {savingCond ? (
                      <Spinner label="保存中…" />
                    ) : condForm.index === null ? (
                      "新增"
                    ) : (
                      "保存"
                    )}
                  </button>
                </div>
              </div>
            )}

            {data.conditional.length > 0 ? (
              <div className="table-wrap">
                <table className="table">
                  <thead>
                    <tr>
                      <th style={{ width: 36 }}>#</th>
                      <th>名称</th>
                      <th>条件 (when)</th>
                      <th>目标模型</th>
                      <th style={{ textAlign: "right" }}>操作</th>
                    </tr>
                  </thead>
                  <tbody>
                    {data.conditional.map((r) => (
                      <tr key={r.index}>
                        <td className="mono">{r.index}</td>
                        <td className="mono">{r.name ?? <span className="muted">(匿名)</span>}</td>
                        <td style={{ fontSize: 12 }}>
                          <ConditionTree when={r.when} />
                        </td>
                        <td className="mono">{r.target_model}</td>
                        <td style={{ textAlign: "right", whiteSpace: "nowrap" }}>
                          <button
                            className="btn btn-ghost btn-sm"
                            disabled={!settings.adminToken || busyEdit || condForm !== null}
                            onClick={() => setCondForm(editCondForm(r))}
                          >
                            编辑
                          </button>{" "}
                          <button
                            className="btn btn-ghost btn-sm"
                            disabled={!settings.adminToken || busyEdit || condForm !== null}
                            onClick={() => removeConditional(data.org_id, r.index)}
                          >
                            {deletingCond === r.index ? <Spinner label="删除中…" /> : "删除"}
                          </button>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            ) : (
              <Empty>无条件路由规则(可能仅配了语义档,或策略为空)。点「+ 新增规则」添加。</Empty>
            )}
          </Card>

          <Card
            title="语义降本档"
            subtitle="类别/话术/目标模型/余弦阈值可编辑(改 FFLOCORE_ROUTING_POLICIES + 热重建 + 失败回滚)"
          >
            <div className="grid grid-2">
              <Field
                label="语义余弦阈值"
                hint={hasSemantic ? "过阈即按目标模型路由(0 < t <= 1)" : undefined}
              >
                {hasSemantic ? (
                  <div style={{ display: "flex", gap: 8, alignItems: "center" }}>
                    <input
                      className="input mono"
                      type="number"
                      step="0.01"
                      min="0"
                      max="1"
                      style={{ width: 120 }}
                      value={thresholdInput}
                      onChange={(e) => setThresholdInput(e.target.value)}
                      disabled={!settings.adminToken || busyEdit}
                    />
                    <button
                      className="btn btn-ghost btn-sm"
                      disabled={
                        !settings.adminToken ||
                        busyEdit ||
                        thresholdInput === String(data.score_threshold)
                      }
                      onClick={() => saveThreshold(data.org_id)}
                    >
                      {savingThreshold ? <Spinner label="保存中…" /> : "保存阈值"}
                    </button>
                  </div>
                ) : (
                  <span className="muted">— 无语义档</span>
                )}
              </Field>
            </div>

            {hasSemantic && (
              <div style={{ marginTop: 12, display: "flex", justifyContent: "flex-end" }}>
                <button
                  className="btn btn-ghost btn-sm"
                  disabled={!settings.adminToken || busyEdit || catForm !== null}
                  onClick={() =>
                    setCatForm({
                      name: "",
                      utterances: "",
                      target_model: "",
                      tier: "cheap",
                      isNew: true,
                    })
                  }
                >
                  + 新增类别
                </button>
              </div>
            )}

            {editError && (
              <div style={{ marginTop: 10 }}>
                <ErrorBox>{editError}</ErrorBox>
              </div>
            )}

            {catForm && (
              <div
                style={{
                  marginTop: 10,
                  display: "grid",
                  gap: 8,
                  padding: 12,
                  border: "1px solid var(--line)",
                  borderRadius: 8,
                  background: "var(--panel)",
                }}
              >
                <Field label="类别名" hint={catForm.isNew ? "可观测命中标签(唯一)" : "原地改:类别名不可变"}>
                  <input
                    className="input mono"
                    value={catForm.name}
                    placeholder="simple-qa"
                    spellCheck={false}
                    autoComplete="off"
                    disabled={!catForm.isNew}
                    onChange={(e) => setCatForm({ ...catForm, name: e.target.value })}
                  />
                </Field>
                <Field label="示例语句(话术)" hint="每行一条,加载期 embed 算质心;至少一条">
                  <textarea
                    className="input mono"
                    rows={3}
                    value={catForm.utterances}
                    placeholder={"what time is it\nhow are you"}
                    spellCheck={false}
                    onChange={(e) => setCatForm({ ...catForm, utterances: e.target.value })}
                  />
                </Field>
                <div className="grid grid-2">
                  <Field
                    label="目标模型"
                    hint="命中后改写到此 model;下拉选已接入模型,也可手填别名"
                  >
                    <Combobox
                      value={catForm.target_model}
                      onChange={(v) => setCatForm({ ...catForm, target_model: v })}
                      options={modelOptions}
                      placeholder="deepseek-v4-flash"
                      mono
                      disabled={busyEdit}
                      ariaLabel="语义类别目标模型"
                    />
                  </Field>
                  <Field label="成本档位" hint="仅作 ROI 观测标签,不影响路由目标">
                    <select
                      className="input"
                      value={catForm.tier}
                      onChange={(e) => setCatForm({ ...catForm, tier: e.target.value })}
                    >
                      {TIERS.map((t) => (
                        <option key={t} value={t}>
                          {TIER_LABELS[t]}（{t}）
                        </option>
                      ))}
                    </select>
                  </Field>
                </div>
                <div style={{ display: "flex", gap: 8, justifyContent: "flex-end" }}>
                  <button
                    className="btn btn-ghost btn-sm"
                    disabled={busyEdit}
                    onClick={() => setCatForm(null)}
                  >
                    取消
                  </button>
                  <button
                    className="btn btn-sm"
                    disabled={!settings.adminToken || busyEdit}
                    onClick={() => saveCategory(data.org_id)}
                  >
                    {savingCat ? <Spinner label="保存中…" /> : catForm.isNew ? "新增" : "保存"}
                  </button>
                </div>
              </div>
            )}

            {data.semantic_categories.length > 0 ? (
              <div className="table-wrap" style={{ marginTop: 10 }}>
                <table className="table">
                  <thead>
                    <tr>
                      <th>类别</th>
                      <th>档位</th>
                      <th>目标模型</th>
                      <th>话术</th>
                      <th style={{ textAlign: "right" }}>操作</th>
                    </tr>
                  </thead>
                  <tbody>
                    {data.semantic_categories.map((c) => (
                      <tr key={c.name}>
                        <td className="mono">{c.name}</td>
                        <td>
                          <Badge tone={tierTone(c.tier)}>{TIER_LABELS[c.tier] ?? c.tier}</Badge>
                        </td>
                        <td className="mono">{c.target_model}</td>
                        <td className="muted" style={{ fontSize: 12 }}>
                          {c.utterances.length} 条
                        </td>
                        <td style={{ textAlign: "right", whiteSpace: "nowrap" }}>
                          <button
                            className="btn btn-ghost btn-sm"
                            disabled={!settings.adminToken || busyEdit || catForm !== null}
                            onClick={() =>
                              setCatForm({
                                name: c.name,
                                utterances: c.utterances.join("\n"),
                                target_model: c.target_model,
                                tier: c.tier,
                                isNew: false,
                              })
                            }
                          >
                            编辑
                          </button>{" "}
                          <button
                            className="btn btn-ghost btn-sm"
                            disabled={!settings.adminToken || busyEdit || catForm !== null}
                            onClick={() => removeCategory(data.org_id, c.name)}
                          >
                            {deletingCat === c.name ? <Spinner label="删除中…" /> : "删除"}
                          </button>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            ) : (
              <Empty>无语义降本类别(可能仅配了条件路由,或策略为空)。</Empty>
            )}
          </Card>
        </>
      )}
    </div>
  );
}
