// 条件路由 `when` 谓词树（C：完整递归编辑）：只读递归展示 + 递归编辑器 + 递归校验。
//
// 「正确性炸弹」= 嵌套布尔树不可静默销毁。C 由**忠实递归编辑器**兜底：[`WhenEditor`] 直接操作
// `Condition` 树（不经扁平 draft），加载=回写、无损往返，能编辑任意 `$and/$or/$not` 嵌套。后端已拆
// B+ 可编辑性闸（仅校验 op/field 合法），故控制台不再有「只读复杂树」分支。
//
// 空 `all`/`any`（vacuous 真/假）后端宽容、本编辑器**禁止**（[`validateWhen`] 拦，避免 footgun）。

import type { CSSProperties } from "react";
import type { Condition } from "../api/types";

/** 叶子条件种类（= Condition 的三个叶子变体的 `type`）。 */
export type LeafKind = "tag" | "model" | "tenant";

export const MATCH_OPS = ["eq", "neq", "prefix", "contains", "in"] as const;
export const TENANT_FIELDS = ["org", "team", "project", "virtual_key"] as const;

/** 匹配算子友好标签（编辑器下拉用）。 */
const OP_LABEL: Record<string, string> = {
  eq: "等于",
  neq: "不等于",
  prefix: "前缀",
  contains: "包含",
  in: "属于(逗号集)",
};

/** 叶子条件（无子树，带类型收窄）。 */
type LeafCondition = Extract<Condition, { type: "tag" | "model" | "tenant" }>;

/** 节点结构种类（与 Condition 变体一一对应；递归编辑器的「节点类型」下拉）。 */
type NodeKind = Condition["type"];

const NODE_KINDS: { key: NodeKind; label: string }[] = [
  { key: "tag", label: "标签" },
  { key: "model", label: "模型名" },
  { key: "tenant", label: "组织维" },
  { key: "all", label: "全部满足 ($and)" },
  { key: "any", label: "任一满足 ($or)" },
  { key: "not", label: "取反 ($not)" },
];

function isLeaf(c: Condition): c is LeafCondition {
  return c.type === "tag" || c.type === "model" || c.type === "tenant";
}

/** 新叶子默认值（tag eq，空值）。 */
export function emptyLeaf(): LeafCondition {
  return { type: "tag", key: "", op: "eq", value: "" };
}

/** 新规则的默认 when（单条 tag 叶子）。 */
export function emptyWhen(): Condition {
  return emptyLeaf();
}

/** 把节点转成另一种结构（保留可保留的工作量）：
 *  - 转叶子：保留 op/value（叶↔叶时）；
 *  - 转 all/any：原是 all/any 仅换 type 保子；否则把当前节点整体作为唯一子（无损包裹）；
 *  - 转 not：把当前节点整体作为被取反子（原已是 not 则不变）。 */
function convertNode(c: Condition, kind: NodeKind): Condition {
  if (c.type === kind) return c;
  if (kind === "tag" || kind === "model" || kind === "tenant") {
    const op = c.type === "tag" || c.type === "model" ? c.op : "eq";
    const value = isLeaf(c) ? c.value : "";
    if (kind === "tag") return { type: "tag", key: c.type === "tag" ? c.key : "", op, value };
    if (kind === "model") return { type: "model", op, value };
    return { type: "tenant", field: c.type === "tenant" ? c.field : "org", value };
  }
  if (kind === "all" || kind === "any") {
    // 组↔组仅换 type 保子（拷贝数组，严格不可变，不与原节点共享引用）；非组则整体作唯一子（无损包裹）。
    if (c.type === "all" || c.type === "any") return { type: kind, conditions: [...c.conditions] };
    return { type: kind, conditions: [c] };
  }
  // not
  return { type: "not", condition: c };
}

/** 递归校验 when 合法（提交前）：返回错误文案或 null。叶必填、禁空组。 */
export function validateWhen(c: Condition): string | null {
  switch (c.type) {
    case "tag":
      if (!c.key.trim()) return "标签条件的「键」不得为空。";
      if (!c.value.trim()) return "条件的「值」不得为空。";
      return null;
    case "model":
      if (!c.value.trim()) return "模型名条件的「值」不得为空。";
      return null;
    case "tenant":
      if (!c.value.trim()) return "组织维条件的「值」不得为空。";
      return null;
    case "not":
      return validateWhen(c.condition);
    case "all":
    case "any": {
      if (c.conditions.length === 0)
        return "「全部满足/任一满足」分组至少需要一个子条件（空组非法）。";
      for (const sub of c.conditions) {
        const err = validateWhen(sub);
        if (err) return err;
      }
      return null;
    }
  }
}

// ───────────────────────── 只读递归展示 ─────────────────────────

/** 叶子的紧凑文本（如 `标签 role 等于 "legal"`）。 */
function leafText(c: Condition): string {
  if (c.type === "tag") return `标签 ${c.key} ${OP_LABEL[c.op] ?? c.op} "${c.value}"`;
  if (c.type === "model") return `模型名 ${OP_LABEL[c.op] ?? c.op} "${c.value}"`;
  if (c.type === "tenant") return `组织.${c.field} = "${c.value}"`;
  return "";
}

/** 只读递归渲染任意谓词树（规则表紧凑展示 / 编辑器旁预览）。 */
export function ConditionTree({ when, depth = 0 }: { when: Condition; depth?: number }) {
  if (isLeaf(when)) {
    return <span className="mono">{leafText(when)}</span>;
  }
  if (when.type === "not") {
    return (
      <span>
        <span className="muted">非(</span>
        <ConditionTree when={when.condition} depth={depth + 1} />
        <span className="muted">)</span>
      </span>
    );
  }
  // all / any
  const joiner = when.type === "all" ? " 且 " : " 或 ";
  return (
    <span>
      {depth > 0 && <span className="muted">(</span>}
      {when.conditions.map((c, i) => (
        <span key={i}>
          {i > 0 && <span className="muted">{joiner}</span>}
          <ConditionTree when={c} depth={depth + 1} />
        </span>
      ))}
      {when.conditions.length === 0 && (
        <span className="muted">{when.type === "all" ? "(空·恒真)" : "(空·恒假)"}</span>
      )}
      {depth > 0 && <span className="muted">)</span>}
    </span>
  );
}

// ───────────────────────── 递归编辑器 ─────────────────────────

/** 叶子的字段输入（key/op/field/value，按种类 switch；不含节点类型下拉——由 WhenEditor 持有）。 */
function LeafControls({
  leaf,
  onChange,
  disabled,
}: {
  leaf: LeafCondition;
  onChange: (l: LeafCondition) => void;
  disabled?: boolean;
}) {
  const valueInput = (
    <input
      className="input mono"
      style={{ flex: 1, minWidth: 100 }}
      placeholder={leaf.type === "tenant" ? "值(如 acme)" : "值"}
      value={leaf.value}
      spellCheck={false}
      autoComplete="off"
      disabled={disabled}
      onChange={(e) => onChange({ ...leaf, value: e.target.value })}
    />
  );
  const opSelect = (op: string, set: (op: string) => void) => (
    <select
      className="input"
      style={{ width: 120 }}
      value={op}
      disabled={disabled}
      onChange={(e) => set(e.target.value)}
    >
      {MATCH_OPS.map((o) => (
        <option key={o} value={o}>
          {OP_LABEL[o]}
        </option>
      ))}
    </select>
  );

  switch (leaf.type) {
    case "tag":
      return (
        <>
          <input
            className="input mono"
            style={{ width: 110 }}
            placeholder="键(如 role)"
            value={leaf.key}
            spellCheck={false}
            autoComplete="off"
            disabled={disabled}
            onChange={(e) => onChange({ ...leaf, key: e.target.value })}
          />
          {opSelect(leaf.op, (op) => onChange({ ...leaf, op }))}
          {valueInput}
        </>
      );
    case "model":
      return (
        <>
          {opSelect(leaf.op, (op) => onChange({ ...leaf, op }))}
          {valueInput}
        </>
      );
    case "tenant":
      return (
        <>
          <select
            className="input"
            style={{ width: 120 }}
            value={leaf.field}
            disabled={disabled}
            onChange={(e) => onChange({ ...leaf, field: e.target.value })}
          >
            {TENANT_FIELDS.map((f) => (
              <option key={f} value={f}>
                {f}
              </option>
            ))}
          </select>
          {valueInput}
        </>
      );
  }
}

interface WhenEditorProps {
  when: Condition;
  onChange: (next: Condition) => void;
  /** 父组提供：移除本节点（顶层 when 不传）。 */
  onRemove?: () => void;
  disabled?: boolean;
  depth?: number;
}

/** 递归 when 编辑器：节点类型下拉 + 按类型渲染（叶=字段行 / all|any=子节点列表 / not=内层递归）。 */
export function WhenEditor({ when, onChange, onRemove, disabled, depth = 0 }: WhenEditorProps) {
  const kindSelect = (
    <select
      className="input"
      style={{ width: 150 }}
      value={when.type}
      disabled={disabled}
      onChange={(e) => onChange(convertNode(when, e.target.value as NodeKind))}
    >
      {NODE_KINDS.map((k) => (
        <option key={k.key} value={k.key}>
          {k.label}
        </option>
      ))}
    </select>
  );
  const removeBtn = onRemove ? (
    <button
      type="button"
      className="btn btn-ghost btn-sm"
      disabled={disabled}
      title="移除此节点"
      onClick={onRemove}
    >
      ×
    </button>
  ) : null;

  // 叶子：节点类型下拉 + 字段输入 + 移除。
  if (isLeaf(when)) {
    return (
      <div style={{ display: "flex", gap: 6, alignItems: "center", flexWrap: "wrap" }}>
        {kindSelect}
        <LeafControls leaf={when} disabled={disabled} onChange={onChange} />
        {removeBtn}
      </div>
    );
  }

  const boxStyle: CSSProperties = {
    display: "grid",
    gap: 6,
    padding: 8,
    borderLeft: "2px solid var(--line)",
    paddingLeft: 10,
  };

  // 取反：节点类型下拉 + 内层递归。
  if (when.type === "not") {
    const inner = when.condition;
    return (
      <div style={boxStyle}>
        <div style={{ display: "flex", gap: 6, alignItems: "center" }}>
          {kindSelect}
          <span className="muted" style={{ fontSize: 12 }}>
            非（以下成立则不命中）
          </span>
          {removeBtn}
        </div>
        <WhenEditor
          when={inner}
          disabled={disabled}
          depth={depth + 1}
          onChange={(child) => onChange({ type: "not", condition: child })}
        />
      </div>
    );
  }

  // all / any：节点类型下拉 + 子节点列表 + 加条件/加分组。
  const group = when;
  const setChild = (i: number, child: Condition) =>
    onChange({ ...group, conditions: group.conditions.map((c, j) => (j === i ? child : c)) });
  const removeChild = (i: number) =>
    onChange({ ...group, conditions: group.conditions.filter((_, j) => j !== i) });
  const addChild = (node: Condition) =>
    onChange({ ...group, conditions: [...group.conditions, node] });

  return (
    <div style={boxStyle}>
      <div style={{ display: "flex", gap: 6, alignItems: "center" }}>
        {kindSelect}
        <span className="muted" style={{ fontSize: 12 }}>
          {group.type === "all" ? "全部子条件都满足" : "任一子条件满足"}
        </span>
        {removeBtn}
      </div>
      <div style={{ display: "grid", gap: 6 }}>
        {group.conditions.map((c, i) => (
          <WhenEditor
            key={i}
            when={c}
            disabled={disabled}
            depth={depth + 1}
            onChange={(child) => setChild(i, child)}
            onRemove={() => removeChild(i)}
          />
        ))}
        {group.conditions.length === 0 && (
          <span className="muted" style={{ fontSize: 12 }}>
            （空组——请加至少一个子条件）
          </span>
        )}
      </div>
      <div style={{ display: "flex", gap: 8 }}>
        <button
          type="button"
          className="btn btn-ghost btn-sm"
          disabled={disabled}
          onClick={() => addChild(emptyLeaf())}
        >
          + 加条件
        </button>
        <button
          type="button"
          className="btn btn-ghost btn-sm"
          disabled={disabled}
          onClick={() => addChild({ type: "all", conditions: [emptyLeaf()] })}
        >
          + 加分组
        </button>
      </div>
    </div>
  );
}
