import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";

interface Account {
  name: string;
  enabled: boolean;
  directory: string;
  status: "not_logged_in" | "available" | "exhausted" | "disabled";
  exhausted_until: number | null;
  login_command: string;
  logged_in: boolean;
  official_usage: Usage | null;
}

interface UsageWindow {
  group: string;
  window: string;
  used_percent: number | null;
  remaining_amount: number | null;
  resets_at: number | null;
  disabled: boolean;
}
interface Usage {
  source: string;
  checked_at: number;
  updated_at: number | null;
  windows: UsageWindow[];
  available: boolean | null;
  error: string | null;
}

const time = (value: number | null) => value === null ? "未提供" : new Date(value * 1000).toLocaleString();

function UsageDetails({ usage, gemini = false }: { usage: Usage | null; gemini?: boolean }) {
  const windows = [...(usage?.windows ?? [])];
  for (const group of gemini ? ["Gemini Models", "Claude and GPT models"] : ["Codex"]) {
    for (const window of ["5h", "weekly"]) {
      if (!windows.some((w) => w.group === group && w.window === window)) {
        windows.push({ group, window, used_percent: null, remaining_amount: null, resets_at: null, disabled: false });
      }
    }
  }
  return <div aria-label={gemini ? "Antigravity 官方用量" : "Codex 官方用量"}>
    {usage?.error && <p role="status">本次查不到：{usage.error}。{usage.updated_at ? "以下保留上次成功数据。" : ""}</p>}
    {windows.map((w) => <p key={`${w.group}-${w.window}`}>
      {w.group} · {w.window === "5h" ? "5 小时" : w.window === "weekly" ? "周额度" : w.window}：
      {w.disabled ? "官方标记暂不适用" : w.used_percent !== null ? `已用 ${Number(w.used_percent.toFixed(1))}%` : w.remaining_amount !== null ? `剩余 ${w.remaining_amount}` : "查不到"}
      {`；重置 ${time(w.resets_at)}；来源 ${usage?.source ?? (gemini ? "Antigravity 官方 agy usage --json" : "Codex 官方 account/rateLimits/read")}；数据更新 ${time(usage?.updated_at ?? null)}`}
    </p>)}
    <p>最近查询：{time(usage?.checked_at ?? null)}</p>
  </div>;
}

interface PoolView {
  accounts: Account[];
  available_count: number;
  total_count: number;
  gemini_usage: Usage | null;
}

interface RowResult { success?: boolean; detail: string }
const STATUS = { not_logged_in: "未登录", available: "可用", exhausted: "额度耗尽", disabled: "已禁用" };

export function CodexAccountsSettings() {
  const [pool, setPool] = useState<PoolView | null>(null);
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const [probing, setProbing] = useState<string | null>(null);
  const [results, setResults] = useState<Record<string, RowResult>>({});
  const [message, setMessage] = useState("");
  const busyRef = useRef(false);
  const mounted = useRef(true);
  const revision = useRef(0);

  const refresh = useCallback(async (official = false) => {
    if (busyRef.current) return;
    if (official) { busyRef.current = true; setBusy(true); }
    const request = ++revision.current;
    try {
      const view = await invoke<PoolView>("codex_account_pool", { action: null, refresh: official });
      if (mounted.current && request === revision.current) setPool(view);
    } catch (err) {
      if (mounted.current && request === revision.current) setMessage(String(err));
    } finally {
      if (official) { busyRef.current = false; if (mounted.current) setBusy(false); }
    }
  }, []);

  useEffect(() => {
    mounted.current = true;
    void refresh(true);
    const timer = window.setInterval(() => void refresh(), 5000);
    let active = true;
    let stopFocus: (() => void) | undefined;
    void getCurrentWindow().onFocusChanged(({ payload: focused }) => {
      if (focused) void refresh(true);
    }).then((stop) => { if (active) stopFocus = stop; else stop(); })
      .catch((err) => { if (active) setMessage(String(err)); });
    return () => {
      active = false;
      mounted.current = false;
      revision.current += 1;
      window.clearInterval(timer);
      stopFocus?.();
    };
  }, [refresh]);

  async function change(action: Record<string, unknown>) {
    if (busyRef.current) return;
    busyRef.current = true;
    revision.current += 1;
    setBusy(true);
    setMessage("");
    try {
      const view = await invoke<PoolView>("codex_account_pool", { action });
      if (mounted.current) {
        setPool(view);
        if (action.type === "add") setName("");
        setMessage(action.type === "sync" ? "已单向同步主配置和 skills" : "已保存");
      }
    } catch (err) {
      if (mounted.current) setMessage(String(err));
    } finally {
      busyRef.current = false;
      if (mounted.current) setBusy(false);
    }
  }

  async function accountAction(account: Account, action: "login" | "probe") {
    if (busyRef.current) return;
    busyRef.current = true;
    revision.current += 1;
    setBusy(true);
    if (action === "probe") setProbing(account.name);
    setResults((prev) => ({ ...prev, [account.name]: { detail: action === "probe" ? "正在验证…" : "正在打开登录终端…" } }));
    try {
      let result: RowResult;
      if (action === "login") {
        await invoke("start_codex_account_login", { name: account.name });
        result = { detail: "已打开登录终端，请在浏览器完成授权；登录后状态会自动刷新。" };
      } else {
        result = await invoke<RowResult>("probe_codex_account", { name: account.name });
      }
      if (mounted.current) setResults((prev) => ({ ...prev, [account.name]: result }));
    } catch (err) {
      if (mounted.current) setResults((prev) => ({ ...prev, [account.name]: { success: false, detail: String(err) } }));
    } finally {
      busyRef.current = false;
      if (mounted.current) { setBusy(false); setProbing(null); void refresh(); }
    }
  }

  return (
    <section className="ag-card" aria-label="Codex 账号池" aria-busy={busy}>
      <div className="section-title">Codex 账号池</div>
      <p className="codex-account-summary" role="status">可用 {pool?.available_count ?? "…"} 个 / 共 {pool?.total_count ?? "…"} 个</p>
      <p>按列表顺序选择可用账号，额度耗尽后自动切号续跑。未配置账号时使用原有默认登录。</p>
      <p>官方用量优先，本地冷却标记仅作查询失败时的兜底。打开页面、窗口重新获得焦点及任务开始和结束时刷新；“验证可用”会消耗极少量额度，成功后清除耗尽标记。</p>
      <button type="button" disabled={busy} onClick={() => void refresh(true)}>{busy ? "查询中…" : "刷新官方用量"}</button>
      {pool === null ? <p>正在读取账号池…</p> : pool.accounts.length === 0 ? <p>尚未配置账号，请在下方添加。</p> : null}
      <ul className="codex-account-list">
        {pool?.accounts.map((account, index) => (
          <li key={account.name} className="codex-account">
            <div className="codex-account-heading">
              <strong>{index + 1}. {account.name}</strong>
              <span className={`codex-account-status codex-account-status-${account.status}`}>
                {STATUS[account.status]}
                {account.status === "exhausted" && account.exhausted_until
                  ? ` · 预计恢复 ${new Date(account.exhausted_until * 1000).toLocaleString()}` : ""}
              </span>
            </div>
            <p>状态依据：{!account.enabled ? "本地禁用设置" : !account.logged_in ? "本地登录文件" : account.official_usage?.available !== null && account.official_usage?.available !== undefined && !account.official_usage.error && Date.now() / 1000 - account.official_usage.checked_at < 60 ? "官方用量" : "本地登录文件 / 冷却缓存（官方可用性未确认）"}</p>
            <UsageDetails usage={account.official_usage} />
            <div className="form-actions">
              <button type="button" className="ag-btn-primary" disabled={busy} onClick={() => void accountAction(account, "login")}>{account.logged_in ? "重新登录" : "登录"}</button>
              <button type="button" disabled={busy || !account.logged_in} onClick={() => void accountAction(account, "probe")}>{probing === account.name ? "验证中…" : "验证可用"}</button>
              <label><input type="checkbox" checked={account.enabled} disabled={busy}
                onChange={(e) => void change({ type: "enable", name: account.name, enabled: e.target.checked })} /> 启用</label>
              <button type="button" disabled={busy || index === 0} onClick={() => void change({ type: "move", name: account.name, delta: -1 })} aria-label={`上移 ${account.name}`}>上移</button>
              <button type="button" disabled={busy || index === pool.accounts.length - 1} onClick={() => void change({ type: "move", name: account.name, delta: 1 })} aria-label={`下移 ${account.name}`}>下移</button>
              <button type="button" disabled={busy} onClick={() => void change({ type: "sync", name: account.name })}>同步配置与 skills</button>
              {account.exhausted_until && <button type="button" disabled={busy} onClick={() => void change({ type: "restore", name: account.name })}>提前恢复</button>}
              <button type="button" disabled={busy} onClick={() => void change({ type: "remove", name: account.name })}>移除</button>
              <button type="button" onClick={() => {
                void navigator.clipboard.writeText(account.login_command)
                  .then(() => setMessage(`${account.name} 的 PowerShell 7 登录命令已复制`))
                  .catch((err) => setMessage(`复制失败，可展开“登录命令与目录”手动选择：${String(err)}`));
              }}>复制登录命令</button>
            </div>
            {results[account.name] && <p role="status" className={results[account.name].success === false ? "codex-account-error" : ""}>{results[account.name].detail}</p>}
            <details>
              <summary>登录命令与目录</summary>
              <p className="codex-account-path">{account.directory}</p>
              <label htmlFor={`codex-login-${index}`}>PowerShell 7 登录命令</label>
              <textarea id={`codex-login-${index}`} readOnly rows={3} value={account.login_command} />
            </details>
          </li>
        ))}
      </ul>
      <div className="section-title">Gemini / Antigravity 官方用量</div>
      <UsageDetails usage={pool?.gemini_usage ?? null} gemini />
      <form onSubmit={(e) => { e.preventDefault(); void change({ type: "add", name }); }}>
        <div className="form-row">
          <label htmlFor="codex-account-name">账号名称</label>
          <input id="codex-account-name" value={name} maxLength={48} required disabled={busy}
            onChange={(e) => setName(e.target.value)} placeholder="例如：工作账号" />
        </div>
        <div className="form-actions">
          <button type="submit" className="ag-btn-primary" disabled={busy || !name.trim()}>添加账号</button>
        </div>
      </form>
      <p>新增时单向复制主 config.toml 和 skills；主环境更新后点击“同步配置与 skills”。更改立即保存，移除保留登录目录。</p>
      <p role="status" aria-live="polite">{message}</p>
    </section>
  );
}
