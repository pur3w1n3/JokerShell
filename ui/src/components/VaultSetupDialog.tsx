import { useRef, useState, type KeyboardEvent } from "react";
import { AlertTriangle, ShieldCheck } from "lucide-react";
import { api } from "../lib/bridge";
import { isImeComposing } from "../lib/ime";
import Mascot from "../lib/mascot";

type Toast = (kind: "error" | "info", text: string) => void;

const inputCls =
  "w-full rounded-lg border border-line/80 bg-input px-2.5 py-1.5 text-xs text-txt1 outline-none transition placeholder:text-txt3 focus:border-accent";

/// 首次启动强制弹框：设置主口令后才能保存任何凭证。不可关闭、不可跳过。
export default function VaultSetupDialog({
  onDone,
  onToast,
  themeLight = false,
}: {
  onDone: () => void | Promise<void>;
  onToast: Toast;
  /** 当前背景是否为浅色：决定吉祥物用深色还是浅色版本。 */
  themeLight?: boolean;
}) {
  const [pass, setPass] = useState("");
  const [confirm, setConfirm] = useState("");
  const [ack, setAck] = useState(false);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const dialogRef = useRef<HTMLDivElement>(null);

  const submit = async () => {
    if (busyRef.current) return;
    if (pass.length < 8) {
      onToast("error", "主口令至少需要 8 个字符");
      return;
    }
    if (pass !== confirm) {
      onToast("error", "两次输入的主口令不一致");
      return;
    }
    if (!ack) {
      onToast("error", "请先确认已了解主口令丢失无法恢复");
      return;
    }
    busyRef.current = true;
    setBusy(true);
    try {
      await api.vaultInitialize(pass);
      setPass("");
      setConfirm("");
      await onDone();
      onToast("info", "凭证保险库已启用，请妥善保存主口令");
    } catch (e) {
      onToast("error", String(e));
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  /** 焦点锁在弹框内，防止 Tab 到被遮挡的主界面绕过强制门禁。 */
  const trapTab = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key !== "Tab") return;
    const nodes = dialogRef.current?.querySelectorAll<HTMLElement>(
      "input:not([disabled]), button:not([disabled])",
    );
    if (!nodes || nodes.length === 0) return;
    const first = nodes[0];
    const last = nodes[nodes.length - 1];
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
  };

  return (
    <div className="fixed inset-0 z-50 grid place-items-center jsh-overlay">
      <div
        ref={dialogRef}
        tabIndex={-1}
        onKeyDown={trapTab}
        className="animate-jsh-pop w-[min(480px,calc(100vw-24px))] rounded-2xl border border-linehi/60 bg-panel/95 p-5 shadow-2xl backdrop-blur"
      >
        <div className="flex items-center gap-3 pb-3">
          <Mascot
            state="thinking"
            tone={themeLight ? "light" : "dark"}
            size={56}
            className="shrink-0"
          />
          <div className="min-w-0">
            <div className="text-md font-bold">首次使用 · 设置主口令</div>
            <div className="pt-0.5 text-2xs text-txt3">
              先设置口令，之后保存的凭证都用它加密
            </div>
          </div>
        </div>

        <div className="mb-4 rounded-lg border border-danger/50 bg-danger/10 p-3">
          <div className="mb-1.5 flex items-center gap-2 text-xs font-bold text-danger">
            <AlertTriangle className="size-4 shrink-0" />
            重要：主口令丢失后无法恢复
          </div>
          <p className="text-2xs leading-relaxed text-txt2">
            所有连接密码、私钥和 NT hash 都会用你设置的主口令加密后保存在本地数据库。
            程序不保存主口令，也没有任何后门或重置入口——一旦忘记，已保存的凭证将
            <span className="font-bold text-danger">永久无法解密</span>
            ，只能删除保险库并重新录入全部连接。
          </p>
        </div>

        <div className="flex flex-col gap-2.5">
          <label className="block">
            <span className="mb-1 block text-2xs font-semibold text-txt2">
              主口令（至少 8 个字符）
            </span>
            <input
              type="password"
              autoFocus
              autoComplete="new-password"
              className={inputCls}
              placeholder="请设置一个长且独特的口令"
              value={pass}
              onChange={(e) => setPass(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !isImeComposing(e)) void submit();
              }}
            />
          </label>
          <label className="block">
            <span className="mb-1 block text-2xs font-semibold text-txt2">
              再次输入主口令
            </span>
            <input
              type="password"
              autoComplete="new-password"
              className={inputCls}
              placeholder="重复输入以确认"
              value={confirm}
              onChange={(e) => setConfirm(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && !isImeComposing(e)) void submit();
              }}
            />
          </label>

          <label className="flex cursor-pointer items-start gap-2 pt-1 text-2xs leading-relaxed text-txt2">
            <input
              type="checkbox"
              checked={ack}
              onChange={(e) => setAck(e.target.checked)}
              className="mt-0.5 accent-accent"
            />
            <span>
              我已了解：主口令丢失后无法找回或重置，已保存的凭证将永久无法解密，
              我会将其妥善保存在安全的地方。
            </span>
          </label>
        </div>

        <div className="mt-5 flex items-center gap-2.5">
          <button
            disabled={busy || pass.length < 8 || pass !== confirm || !ack}
            onClick={() => void submit()}
            className="flex h-9 flex-1 items-center justify-center gap-2 rounded-lg bg-accent text-xs font-bold text-onaccent shadow-[0_4px_14px_-6px_var(--color-accent)] transition hover:brightness-110 disabled:opacity-50"
          >
            <ShieldCheck className="size-4" />
            {busy ? "正在初始化…" : "设置主口令并启用"}
          </button>
        </div>
        <p className="pt-2 text-center text-2xs text-txt3">
          加密方案：Argon2id 派生密钥 + AES-256-GCM，密钥仅存于内存，锁定即清零
        </p>
      </div>
    </div>
  );
}
