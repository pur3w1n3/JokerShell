import { useEffect, useRef, useState } from "react";
import { Check, X } from "lucide-react";
import { isImeComposing } from "../lib/ime";

/**
 * 主题化「文本输入」模态框，替代浏览器原生的 window.prompt。
 *
 * 特性：
 * - 深色卡片 / accent 主按钮，与 NewConnectionDialog、VaultSetupDialog 同风格；
 * - 输入框自动聚焦，Enter 提交、Esc / 点击遮罩取消；
 * - 支持校验、空值放行（如 sudo 密码留空使用会话凭证）、异步提交 loading；
 * - 复用于 Connections 的工作区/分组输入，以及文件面板的 sudo 密码输入。
 */

const inputCls =
  "w-full rounded-lg border border-line/80 bg-input px-3 py-2 text-xs text-txt1 outline-none transition placeholder:text-txt3 focus:border-accent disabled:opacity-60";

export type PromptDialogProps = {
  /** 是否显示；false 时不渲染任何节点。 */
  open: boolean;
  /** 标题。 */
  title: string;
  /** 标题下方的说明文案，支持 \n 换行。 */
  message?: string;
  /** 可选预设项（单选）；点击会填入输入框，也可继续手动输入自定义值。 */
  choices?: { label: string; value: string; description?: string }[];
  /** 预设项列表标题（默认「选择已有项」）。 */
  choicesLabel?: string;
  /** 输入框上方的字段名。 */
  label?: string;
  placeholder?: string;
  defaultValue?: string;
  confirmText?: string;
  cancelText?: string;
  /** text 普通文本 / password 密码输入。 */
  inputType?: "text" | "password";
  /** 允许空值提交（例如 sudo 密码留空表示用会话密码 / NOPASSWD）。 */
  allowEmpty?: boolean;
  /** 空值相关的提示文案。 */
  emptyHint?: string;
  /** 外部忙碌状态（可选；内部在 onConfirm 为 Promise 时也会显示 loading）。 */
  busy?: boolean;
  /** 自定义校验：返回错误文案则阻止提交。 */
  validate?: (value: string) => string | null;
  /** 异步回调风格：确认时把输入值交回调用方。 */
  onConfirm: (value: string) => void | Promise<void>;
  onCancel: () => void;
};

/** 调用方只需提供这些字段，open / onCancel 由渲染处补齐。 */
export type PromptRequest = Pick<
  PromptDialogProps,
  | "title"
  | "message"
  | "choices"
  | "choicesLabel"
  | "label"
  | "placeholder"
  | "defaultValue"
  | "confirmText"
  | "inputType"
  | "allowEmpty"
  | "emptyHint"
  | "validate"
  | "onConfirm"
>;

export default function PromptDialog({
  open,
  title,
  message,
  choices,
  choicesLabel = "选择已有项",
  label,
  placeholder,
  defaultValue = "",
  confirmText = "确定",
  cancelText = "取消",
  inputType = "text",
  allowEmpty = false,
  emptyHint,
  busy = false,
  validate,
  onConfirm,
  onCancel,
}: PromptDialogProps) {
  const [value, setValue] = useState(defaultValue);
  const [error, setError] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  // 每次打开时用最新默认值重置输入框 / 错误，并聚焦输入框。
  useEffect(() => {
    if (!open) return;
    setValue(defaultValue);
    setError("");
    inputRef.current?.focus();
  }, [open, defaultValue]);

  if (!open) return null;

  const locked = busy || submitting;

  const submit = async () => {
    if (locked) return;
    if (!allowEmpty && !value.trim()) {
      setError("输入不能为空");
      return;
    }
    const err = validate?.(value);
    if (err) {
      setError(err);
      return;
    }
    setError("");
    setSubmitting(true);
    try {
      await onConfirm(value);
      setSubmitting(false);
      onCancel();
    } catch (e) {
      setError(String(e));
      setSubmitting(false);
    }
  };

  return (
    <div
      data-modal="true"
      className="fixed inset-0 z-[80] grid place-items-center jsh-overlay"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !locked) onCancel();
      }}
    >
      <div
        className="animate-jsh-pop w-[min(420px,calc(100vw-24px))] rounded-2xl border border-linehi/60 bg-panel/95 p-5 shadow-2xl backdrop-blur"
        onKeyDown={(e) => {
          if (e.key === "Escape" && !locked) {
            e.stopPropagation();
            onCancel();
          }
        }}
      >
        <div className="flex items-center pb-3">
          <span className="text-md font-bold text-txt1">{title}</span>
          <div className="flex-1" />
          <button
            type="button"
            aria-label="关闭"
            className="grid size-7 place-items-center rounded-lg text-txt2 transition hover:bg-raised hover:text-txt1 disabled:opacity-40"
            onClick={onCancel}
            disabled={locked}
          >
            <X className="size-4" />
          </button>
        </div>

        {message && (
          <div className="whitespace-pre-wrap pb-3 text-xs leading-relaxed text-txt2">
            {message}
          </div>
        )}
        {choices && choices.length > 0 && (
          <div className="pb-3">
            <div className="pb-1.5 text-2xs font-semibold text-txt3">
              {choicesLabel}
            </div>
            <div className="max-h-48 space-y-1 overflow-y-auto rounded-xl border border-line/70 bg-input/40 p-1.5">
              {choices.map((c, idx) => {
                const active = value === c.value;
                return (
                  <button
                    key={`${c.value}::${idx}`}
                    type="button"
                    disabled={locked}
                    onClick={() => {
                      setValue(c.value);
                      if (error) setError("");
                      inputRef.current?.focus();
                    }}
                    className={`flex w-full items-center gap-2 rounded-md px-2.5 py-1.5 text-left text-xs transition disabled:opacity-50 ${
                      active
                        ? "bg-accentdim font-semibold text-accent"
                        : "text-txt2 hover:bg-raised/70 hover:text-txt1"
                    }`}
                  >
                    <span className="min-w-0 flex-1 truncate">{c.label}</span>
                    {c.description && (
                      <span className="shrink-0 text-2xs font-normal text-txt3">
                        {c.description}
                      </span>
                    )}
                    {active && <Check className="size-3.5 shrink-0" />}
                  </button>
                );
              })}
            </div>
          </div>
        )}
        {label && (
          <div className="pb-1.5 text-2xs font-semibold text-txt3">{label}</div>
        )}
        <input
          ref={inputRef}
          autoFocus
          type={inputType}
          className={inputCls}
          placeholder={placeholder}
          value={value}
          disabled={locked}
          onChange={(e) => {
            setValue(e.target.value);
            if (error) setError("");
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !isImeComposing(e)) {
              e.preventDefault();
              void submit();
            }
          }}
        />
        {emptyHint && (
          <div className="pt-1.5 text-2xs leading-relaxed text-txt3">
            {emptyHint}
          </div>
        )}
        {error && <div className="pt-1.5 text-2xs text-danger">{error}</div>}

        <div className="flex justify-end gap-2 pt-4">
          <button
            type="button"
            className="h-8 rounded-lg border border-line/80 bg-raised/60 px-3 text-xs text-txt2 transition hover:border-linehi hover:bg-raised hover:text-txt1 disabled:opacity-50"
            onClick={onCancel}
            disabled={locked}
          >
            {cancelText}
          </button>
          <button
            type="button"
            className="h-8 rounded-lg bg-accent px-3.5 text-xs font-semibold text-onaccent shadow-[0_4px_12px_-6px_var(--color-accent)] transition hover:brightness-110 disabled:opacity-50"
            onClick={() => void submit()}
            disabled={locked}
          >
            {locked ? "处理中…" : confirmText}
          </button>
        </div>
      </div>
    </div>
  );
}
