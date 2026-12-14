// 小型展示基元：Badge / Card / Field / CopyButton / Spinner / Empty / Combobox。
import { useEffect, useRef, useState, type ReactNode } from "react";

type Tone = "ok" | "warn" | "err" | "muted" | "info" | "accent";

export function Badge({ tone = "muted", children }: { tone?: Tone; children: ReactNode }) {
  return <span className={`badge badge-${tone}`}>{children}</span>;
}

export function Dot({ tone = "muted" }: { tone?: Tone }) {
  return <span className={`dot dot-${tone}`} aria-hidden />;
}

export function Card({
  title,
  subtitle,
  actions,
  children,
}: {
  title?: ReactNode;
  subtitle?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="card">
      {(title || actions) && (
        <header className="card-head">
          <div>
            {title && <h2 className="card-title">{title}</h2>}
            {subtitle && <p className="card-sub">{subtitle}</p>}
          </div>
          {actions && <div className="card-actions">{actions}</div>}
        </header>
      )}
      <div className="card-body">{children}</div>
    </section>
  );
}

export function Field({
  label,
  hint,
  children,
}: {
  label: ReactNode;
  hint?: ReactNode;
  children: ReactNode;
}) {
  return (
    <label className="field">
      <span className="field-label">{label}</span>
      {children}
      {hint && <span className="field-hint">{hint}</span>}
    </label>
  );
}

/** 复制到剪贴板，成功与否如实返回。
 *
 *  `navigator.clipboard` **只在安全上下文存在**（https / localhost）——裸 IP + http 打开控制台时
 *  它是 undefined，直接 `.writeText()` 抛 TypeError。故此处回退到 execCommand（已废弃但各浏览器仍支持，
 *  且不要求安全上下文），并把失败如实上报：签发 vkey / admin 凭证的明文**只回显这一次**，静默失败会让
 *  用户以为已复制、关掉弹窗即永久丢失。 */
async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    /* 落到下面的 execCommand 回退 */
  }
  // ⚠️ 摘除必须走 finally：execCommand 已废弃，某些环境下不是抛异常就是根本不存在。若只在正常路径
  // removeChild，抛异常时这个**带着明文密钥**的 textarea 会永久留在 body 下（React 管不到它，弹窗
  // 关掉也不会消失），且每重试一次多漏一个。
  const ta = document.createElement("textarea");
  try {
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.top = "0";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    ta.remove();
  }
}

export function CopyButton({ text, label = "复制" }: { text: string; label?: string }) {
  const [state, setState] = useState<"idle" | "done" | "failed">("idle");
  return (
    <button
      type="button"
      className="btn btn-ghost btn-sm"
      title={state === "failed" ? "剪贴板不可用（http 裸 IP 访问时浏览器禁用剪贴板），请手动选中左侧文本复制" : undefined}
      onClick={async () => {
        const ok = await copyText(text);
        setState(ok ? "done" : "failed");
        setTimeout(() => setState("idle"), ok ? 1500 : 5000);
      }}
    >
      {state === "done" ? "已复制 ✓" : state === "failed" ? "复制失败,请手动选中" : label}
    </button>
  );
}

export function Spinner({ label }: { label?: string }) {
  return (
    <span className="spinner-wrap">
      <span className="spinner" aria-hidden />
      {label && <span className="spinner-label">{label}</span>}
    </span>
  );
}

export function Empty({ children }: { children: ReactNode }) {
  return <div className="empty">{children}</div>;
}

/** 一个下拉候选项：`value` 入框/回传,`label` 仅展示（如组织名）。 */
export interface ComboboxOption {
  value: string;
  label?: string;
}

interface ComboboxProps {
  value: string;
  onChange: (v: string) => void;
  options: ComboboxOption[];
  placeholder?: string;
  disabled?: boolean;
  /** 等宽字体（org_id / 各种 id 用）。 */
  mono?: boolean;
  /** 回车回调（如触发检索）。 */
  onEnter?: () => void;
  ariaLabel?: string;
}

/**
 * 可自由输入的下拉选择框（替代原生 `<input list><datalist>`）。
 *
 * 为什么不用原生 datalist：原生下拉是「自动完成」语义——浏览器恒用输入框当前文本过滤候选，
 * 值一旦等于某选项，候选只剩它自己，于是「选过一次就无法再下拉换选」（须先清空）。本组件改为
 * 「选择器」语义：**当前值正好命中某选项（= 已选定态）时展示全部候选**，重选天然可用；用户正在
 * 敲半截时才按子串过滤。聚焦/点 ▾ 即展开；点击外部 / Esc 收起；始终允许手填（org 清单可能不完备）。
 */
export function Combobox({
  value,
  onChange,
  options,
  placeholder,
  disabled,
  mono,
  onEnter,
  ariaLabel,
}: ComboboxProps) {
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);

  // 点击组件外部即收起（下拉是浮层,须手动管生命周期）。
  useEffect(() => {
    if (!open) return;
    function onDocDown(e: MouseEvent) {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) setOpen(false);
    }
    document.addEventListener("mousedown", onDocDown);
    return () => document.removeEventListener("mousedown", onDocDown);
  }, [open]);

  const q = value.trim().toLowerCase();
  // 已选定态（当前值精确等于某选项）或空 → 展示全部（让重选可用）；否则按子串过滤。
  const exact = options.some((o) => o.value.toLowerCase() === q);
  const shown =
    q === "" || exact
      ? options
      : options.filter(
          (o) =>
            o.value.toLowerCase().includes(q) || (o.label ?? "").toLowerCase().includes(q),
        );

  return (
    <div className={`combobox ${disabled ? "is-disabled" : ""}`} ref={rootRef}>
      <div className="combobox-control">
        <input
          className={`input ${mono ? "mono" : ""}`}
          value={value}
          placeholder={placeholder}
          disabled={disabled}
          spellCheck={false}
          autoComplete="off"
          aria-label={ariaLabel}
          role="combobox"
          aria-expanded={open}
          onChange={(e) => {
            onChange(e.target.value);
            if (!open) setOpen(true);
          }}
          onFocus={() => setOpen(true)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              setOpen(false);
              onEnter?.();
            } else if (e.key === "Escape") {
              setOpen(false);
            }
          }}
        />
        {options.length > 0 && !disabled && (
          <button
            type="button"
            className="combobox-toggle"
            tabIndex={-1}
            aria-label="展开选项"
            // mousedown + preventDefault：不让输入框先 blur，否则 toggle 与外部点击收起打架。
            onMouseDown={(e) => {
              e.preventDefault();
              setOpen((v) => !v);
            }}
          >
            ▾
          </button>
        )}
      </div>
      {open && !disabled && shown.length > 0 && (
        <ul className="combobox-list" role="listbox">
          {shown.map((o) => (
            <li
              key={o.value}
              role="option"
              aria-selected={o.value === value}
              className={`combobox-option ${o.value === value ? "is-selected" : ""}`}
              // mousedown 抢在 input blur 前选中（onClick 会因 blur 先关闭浮层而丢失）。
              onMouseDown={(e) => {
                e.preventDefault();
                onChange(o.value);
                setOpen(false);
              }}
            >
              <span className="combobox-option-value">{o.value}</span>
              {o.label && o.label !== o.value && (
                <span className="combobox-option-label">{o.label}</span>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

export function ErrorBox({ children }: { children: ReactNode }) {
  return (
    <div className="errorbox" role="alert">
      {children}
    </div>
  );
}
