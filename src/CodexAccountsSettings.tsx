import { useCallback, useEffect, useRef, useState } from "react";
import { invoke as native } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { usageGroupQuotaStatus } from "./quotaWait";

interface Account {
  name: string;
  enabled: boolean;
  directory: string;
  status: "not_logged_in" | "available" | "exhausted" | "disabled";
  exhausted_until: number | null;
  reset_unknown?: boolean;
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

function UsageDetails({ usage, group = "Codex" }: { usage: Usage | null; group?: string }) {
  const windows = usage?.windows.filter((w) => w.group === group) ?? [];
  if (!usage || usage.error || !windows.some((w) => w.used_percent !== null || w.disabled)) {
    return <p className="quota-unavailable" role="status">用量暂不可用</p>;
  }
  return <div className="quota-windows">
    {["5h", "weekly"].map((window) => {
      const w = windows.find((w) => w.window === window);
      const remaining = w?.used_percent == null ? null : Math.max(0, Math.min(100, 100 - w.used_percent));
      const tone = remaining === 0 ? "empty" : remaining !== null && remaining <= 25 ? "low" : "good";
      return <div className={`quota-window quota-${tone}`} key={window}>
        <div className="quota-window-heading"><span>{window === "5h" ? "5 小时" : "周额度"}</span>
          <strong>{w?.disabled ? "暂不适用" : remaining === null ? "用量暂不可用" : `${Number(remaining.toFixed(1))}% 剩余`}</strong>
        </div>
        {remaining !== null && !w?.disabled && <div className="quota-track" role="progressbar" aria-label={`${window === "5h" ? "5 小时" : "周额度"}剩余额度`} aria-valuemin={0} aria-valuemax={100} aria-valuenow={remaining}>
          <span style={{ width: `${remaining}%` }} />
        </div>}
        <div className="quota-reset">重置 {w?.resets_at ? new Date(w.resets_at * 1000).toLocaleString("zh-CN", { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false }) : "—"}</div>
      </div>;
    })}
  </div>;
}

interface PoolView {
  revision: string;
  accounts: Account[];
  available_count: number;
  total_count: number;
  next_session: string | null;
  gemini_usage: Usage | null;
}

interface RowResult { success?: boolean; detail: string; code?: string }
const STATUS = { not_logged_in: "未登录", available: "可用", exhausted: "额度耗尽", disabled: "已禁用" };
const formatRecoveryTime = (seconds: number | null | undefined) =>
  seconds ? new Date(seconds * 1000).toLocaleString("zh-CN", { hour12: false }) : "未知";

export function CodexAccountsSettings({remoteInvoke}:{remoteInvoke?:typeof native}) {
  const invoke=remoteInvoke??native;
  const [pool, setPool] = useState<PoolView | null>(null);
  const [name, setName] = useState("");
  const [querying, setBusy] = useState(false);
  const [saving, setSaving] = useState(false);
  const [probing, setProbing] = useState<string | null>(null);
  const [results, setResults] = useState<Record<string, RowResult>>({});
  const [message, setMessage] = useState("");
  const busyRef = useRef(false);
  const savingRef = useRef(false);
  const mounted = useRef(true);
  const revision = useRef(0);
  const quotaDialog = useRef<HTMLDialogElement>(null);
  const addDialog = useRef<HTMLDialogElement>(null);
  const [quotaTarget, setQuotaTarget] = useState<{ name: string; group: string } | null>(null);

  function showQuota(name: string, group: string) {
    setQuotaTarget({ name, group });
    quotaDialog.current?.showModal();
  }

  const reading = useRef(false);
  const refresh = useCallback(async (official = false) => {
    if (busyRef.current || savingRef.current || reading.current) return;
    reading.current = true;
    if (official) { busyRef.current = true; setBusy(true); }
    const request = ++revision.current;
    try {
      const view = await invoke<PoolView>("codex_account_pool", { action: null, refresh: official });
      if (mounted.current && request === revision.current) setPool(view);
    } catch (err) {
      if (mounted.current && request === revision.current) setMessage(String(err));
    } finally {
      reading.current = false;
      if (official) { busyRef.current = false; if (mounted.current) setBusy(false); }
    }
  }, []);

  useEffect(() => {
    let active = true;
    mounted.current = true;
    void refresh().then(() => { if (active) void refresh(true); });
    const timer = window.setInterval(() => void refresh(), 5000);
    let stopFocus: (() => void) | undefined;
    if(!remoteInvoke) void getCurrentWindow().onFocusChanged(({ payload: focused }) => {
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
    if (savingRef.current || (busyRef.current && action.type !== "enable")) return;
    savingRef.current = true;
    revision.current += 1;
    setSaving(true);
    setMessage("");
    try {
      const view = await invoke<PoolView>("codex_account_pool", { action, revision: pool?.revision });
      if (mounted.current) {
        setPool(view);
        if (action.type === "add") { setName(""); addDialog.current?.close(); }
        setMessage(action.type === "sync" ? "已单向同步主配置和 skills" : "已保存");
      }
    } catch (err) {
      if (mounted.current) setMessage(String(err));
    } finally {
      savingRef.current = false;
      if (mounted.current) setSaving(false);
    }
  }

  async function accountAction(account: Account, action: "login" | "device" | "probe") {
    if (busyRef.current || savingRef.current || !account.enabled) return;
    busyRef.current = true;
    revision.current += 1;
    setBusy(true);
    if (action === "probe") setProbing(account.name);
    setResults((prev) => ({ ...prev, [account.name]: { detail: action === "probe" ? "正在验证…" : action === "device" ? "正在申请设备码…" : "正在打开登录终端…" } }));
    try {
      let result: RowResult;
      if (action === "device") {
        const code = await invoke<string>("start_codex_device_login", { name: account.name });
        result = { code, detail:"请在手机浏览器输入下方一次性设备码，完成授权后返回。请勿转发设备码。" };
      } else if (action === "login") {
        await invoke("start_codex_account_login", { name: account.name });
        result = { detail: "已在电脑打开登录终端，请在电脑浏览器完成授权；登录后状态会自动刷新。" };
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

  const busy = querying || saving;
  return (
    <section className="ag-card" aria-label="Codex 账号池" aria-busy={busy}>
      <div className="account-pool-header">
        <div><div className="section-title">Codex 账号池</div><p className="codex-account-summary" role="status">可用 {pool?.available_count ?? "…"} 个 / 共 {pool?.total_count ?? "…"} 个</p></div>
        <div className="account-pool-toolbar"><button type="button" disabled={busy} onClick={() => void refresh(true)}>{querying ? "查询中…" : "刷新用量"}</button><button type="button" className="ag-btn-primary" disabled={busy} onClick={() => { setMessage(""); addDialog.current?.showModal(); }}>＋ 添加账号</button></div>
      </div>
      {pool?.next_session && <p className="settings-hint" role="status">新会话首选 {pool.next_session}</p>}
      {pool && pool.accounts.length > 0 && pool.accounts.every(a => !a.enabled) &&
        <p className="codex-account-error" role="alert">Codex 账号已全部禁用，请先解禁至少一个账号。</p>}
      <p className="settings-hint">新会话优先选择 5 小时和周额度均剩余 100% 的账号，其次选择 5 小时剩余 100% 且周额度剩余较多的账号。其余账号先比周额度，再比 5 小时额度，剩余多的优先。同级同额按列表顺序选择。验证可用会发起一次简短模型请求。</p>
      {pool === null ? <p>正在读取账号池…</p> : pool.accounts.length === 0 ? <p>尚未配置账号，请点击“添加账号”。</p> : null}
      <ul className="codex-account-list">
        {pool?.accounts.map((account, index) => (
          <li key={account.name} className="codex-account">
            <button type="button" className="codex-account-heading" aria-label={`查看 ${account.name} 额度`} onClick={() => showQuota(account.name, "Codex")}>
              <strong>{index + 1}. {account.name}</strong>
              <span className={`codex-account-status codex-account-status-${account.status}`}>
                {STATUS[account.status]}
              </span>
            </button>
            <UsageDetails usage={account.official_usage} />
            {account.status === "exhausted" && (
              <p className="settings-hint">
                预计恢复 {formatRecoveryTime(account.reset_unknown ? null : account.exhausted_until)} · 自动检测恢复后自动继续
              </p>
            )}
            <div className="form-actions">
              <button type="button" disabled={saving} aria-label={`${account.enabled ? "禁用" : "解禁"} ${account.name}`}
                onClick={() => void change({ type: "enable", name: account.name, enabled: !account.enabled })}>
                {account.enabled ? "禁用" : "解禁"}
              </button>
              {remoteInvoke && <button type="button" className="ag-btn-primary" disabled={busy || !account.enabled} onClick={() => void accountAction(account, "device")}>手机授权</button>}
              <button type="button" className="ag-btn-primary" disabled={busy || !account.enabled} onClick={() => void accountAction(account, "login")}>{remoteInvoke ? "电脑登录" : account.logged_in ? "重新登录" : "登录"}</button>
              <button type="button" disabled={busy || !account.enabled || !account.logged_in} onClick={() => void accountAction(account, "probe")}>{probing === account.name ? "验证中…" : "验证可用"}</button>
            </div>
            {account.enabled && results[account.name] && <p role="status" className={results[account.name].success === false ? "codex-account-error" : "settings-hint"}>{results[account.name].detail}</p>}
            {account.enabled && results[account.name]?.code && <div className="form-actions">
              <strong>{results[account.name].code}</strong>
              <button type="button" onClick={()=>void native("open_device_login").catch(e=>setMessage(String(e)))}>打开 OpenAI 授权页</button>
            </div>}
            <button type="button" className="account-manage-trigger" aria-label={`管理 ${account.name}`} onClick={() => showQuota(account.name, "Codex")}>管理账号 ↗</button>
          </li>
        ))}
      </ul>
      <div className="section-title">Gemini / Antigravity 官方用量</div>
      <div className="quota-groups">
        {["Gemini Models", "Claude and GPT models"].map((group) => {
          const groupStatus = usageGroupQuotaStatus(
            pool?.gemini_usage?.windows,
            group,
            Boolean(pool?.gemini_usage?.error),
          );
          return <div className="quota-group" key={group}>
            <button type="button" className="codex-account-heading" onClick={() => showQuota(group === "Gemini Models" ? "Gemini 模型池" : "伙伴模型池", group)}>
              <strong>{group === "Gemini Models" ? "Gemini 模型池" : "伙伴模型池"}</strong>
              {groupStatus ? (
                <span className={`codex-account-status codex-account-status-${groupStatus.status}`}>
                  {STATUS[groupStatus.status]}
                </span>
              ) : (
                <span aria-hidden="true">↗</span>
              )}
            </button>
            <UsageDetails usage={pool?.gemini_usage ?? null} group={group} />
            {groupStatus?.status === "exhausted" && (
              <p className="settings-hint">
                预计恢复 {formatRecoveryTime(groupStatus.resetAt)} · 自动检测恢复后自动继续
              </p>
            )}
          </div>;
        })}
      </div>
      <dialog ref={quotaDialog} className="quota-popover" aria-labelledby="quota-dialog-title" onClose={() => setQuotaTarget(null)} onClick={(e) => { if (e.target === e.currentTarget) quotaDialog.current?.close(); }}>
        <div className="quota-popover-header"><h2 id="quota-dialog-title">{quotaTarget?.name}</h2><button type="button" autoFocus aria-label="关闭额度详情" onClick={() => quotaDialog.current?.close()}>×</button></div>
        <UsageDetails usage={quotaTarget?.group === "Codex" ? pool?.accounts.find((a) => a.name === quotaTarget.name)?.official_usage ?? null : pool?.gemini_usage ?? null} group={quotaTarget?.group} />
        {quotaTarget?.group === "Codex" && pool?.accounts.map((account, index) => account.name === quotaTarget.name ? (
            <div key={account.name} className="account-management">
              <h3>账号操作</h3>
              <div className="account-actions">
              <label><input type="checkbox" checked={account.enabled} disabled={saving}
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
            <details>
              <summary>登录命令与目录</summary>
              <p className="codex-account-path">{account.directory}</p>
              <label htmlFor={`codex-login-${index}`}>PowerShell 7 登录命令</label>
              <textarea id={`codex-login-${index}`} readOnly rows={3} value={account.login_command} />
            </details>
            </div>
        ) : null)}
      </dialog>
      <dialog ref={addDialog} className="quota-popover add-account-dialog" aria-labelledby="add-account-title" onClick={(e) => { if (e.target === e.currentTarget) addDialog.current?.close(); }}>
        <div className="quota-popover-header"><h2 id="add-account-title">添加 Codex 账号</h2><button type="button" aria-label="关闭添加账号" onClick={() => addDialog.current?.close()}>×</button></div>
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
        <p className="settings-hint">新增后完成登录即可使用。移除账号会保留本地登录目录。</p>
        <p role="status">{message}</p>
      </dialog>
      <p role="status" aria-live="polite">{message}</p>
    </section>
  );
}
