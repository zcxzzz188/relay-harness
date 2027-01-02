import { useCallback, useEffect, useRef, useState } from "react";
import { invoke as native } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { ChevronRight, Plus, X } from "lucide-react";
import { usageGroupQuotaStatus } from "./quotaWait";
import { Collapsible, Progress, Switch } from "./ui/primitives";
import "./mobile/accounts.css";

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

function windowLabel(name: string) {
  switch (name) {
    case "5h": case "5 小时": return "5 小时额度";
    case "weekly": case "周": return "周额度";
    case "daily": case "每日": return "每日额度";
    case "24h": return "24 小时额度";
    default: return name || "未知窗口";
  }
}

// Both APIs report a used percentage and, independently, a remaining quantity.
export function QuotaWindow({ group, window, used, amount, disabled, reset, unknown = "剩余额度未知" }: {
  group: string; window: string; used: number | null; amount: number | null;
  disabled: boolean; reset: string | null; unknown?: string;
}) {
  const label = windowLabel(window);
  const remaining = disabled || used == null || !Number.isFinite(used)
    ? null : Math.max(0, Math.min(100, 100 - used));
  const quantity = amount != null && Number.isFinite(amount) ? `剩余 ${amount}` : null;
  const value = disabled ? "未启用" : remaining === null
    ? quantity ?? unknown : `剩余 ${Number(remaining.toFixed(1))}%`;
  const tone = remaining === null ? undefined : remaining === 0 ? "empty" : remaining <= 25 ? "low" : "good";
  return <div className="usage-window" data-tone={tone}>
    <div className="usage-line"><span>{label}</span><strong>{value}</strong></div>
    {remaining !== null && <Progress label={`${group} ${label}剩余比例`} value={remaining} aria-valuetext={value} />}
    {!disabled && <small>{remaining !== null && quantity ? `${quantity} · ` : ""}{reset ? `${reset} 重置` : "重置时间未知"}</small>}
  </div>;
}

export const quotaGroupLabel = (group: string) => group === "Gemini Models" ? "Gemini 模型池"
  : group === "Claude and GPT models" ? "伙伴模型池" : group || "未知分组";

function UsageDetails({ usage, group }: { usage: Usage | null; group?: string }) {
  const name = group ?? "Codex";
  const windows = usage?.windows?.filter(w => w.group.toLowerCase() === name.toLowerCase()) ?? [];
  if (!usage || usage.error || !windows.length) {
    return <p className="settings-hint" role="status">{usage?.error || "用量暂不可用"}，剩余额度未知</p>;
  }
  // Only Codex has two expected windows. Keep all other reported windows, including repeats.
  const missing = group === undefined ? ["5h", "weekly"].filter(key => !windows.some(w => w.window === key)) : [];
  return <div className="usage-windows">
    {windows.map((w, i) => <QuotaWindow key={i} group={name} window={w.window}
      used={w.used_percent} amount={w.remaining_amount} disabled={w.disabled}
      reset={w.resets_at ? new Date(w.resets_at * 1000).toLocaleString("zh-CN", {
        month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false,
      }) : null} />)}
    {missing.map(key => <small className="usage-missing" key={key}>未收到{windowLabel(key)}数据，剩余额度未知</small>)}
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
  const [quotaTarget, setQuotaTarget] = useState<{ name: string; group?: string } | null>(null);

  function showQuota(name: string, group?: string) {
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
  const gemini = pool?.gemini_usage;
  const stale = gemini && !gemini.error && Date.now() / 1000 - gemini.checked_at >= 60;
  const groups = new Map(["Gemini Models", "Claude and GPT models"].map(group => [group.toLowerCase(), group]));
  for (const {group} of pool?.gemini_usage?.windows ?? []) {
    if (!groups.has(group.toLowerCase())) groups.set(group.toLowerCase(), group);
  }
  // The phone's existing Back handler closes the open native settings dialog.
  const dialogClass = `settings-dialog ui-popup ${remoteInvoke ? "ui-sheet" : "ui-dialog"}`;
  return (
    <section className="settings-section" aria-label="Codex 账号池" aria-busy={busy}>
      <div className="settings-head">
        <div><h2>Codex 账号池</h2><p role="status">可用 {pool?.available_count ?? "…"} 个 / 共 {pool?.total_count ?? "…"} 个</p></div>
        <div className="settings-actions">
          <button type="button" disabled={busy} onClick={() => void refresh(true)}>{querying ? "查询中…" : "刷新用量"}</button>
          <button type="button" className="ag-btn-primary" disabled={busy} onClick={() => { setMessage(""); addDialog.current?.showModal(); }}>
            <Plus size={16} aria-hidden />添加账号
          </button>
        </div>
      </div>
      {pool?.next_session && <p className="settings-hint" role="status">新会话首选 {pool.next_session}</p>}
      {pool && pool.accounts.length > 0 && pool.accounts.every(a => !a.enabled) &&
        <p className="codex-account-error" role="alert">Codex 账号已全部禁用，请先解禁至少一个账号。</p>}
      <p className="settings-hint">新会话优先选择 5 小时和周额度均剩余 100% 的账号，其次选择 5 小时剩余 100% 且周额度剩余较多的账号。其余账号先比周额度，再比 5 小时额度，剩余多的优先。同级同额按列表顺序选择。验证可用会发起一次简短模型请求。</p>
      {pool === null ? <p>正在读取账号池…</p> : pool.accounts.length === 0 ? <p>尚未配置账号，请点击“添加账号”。</p> : null}
      <ul className="account-list">
        {pool?.accounts.map((account, index) => (
          <li key={account.name} className="account-row">
            <button type="button" className="account-heading" aria-label={`查看 ${account.name} 额度`} onClick={() => showQuota(account.name)}>
              <strong>{index + 1}. {account.name}</strong>
              <span className="account-state" data-status={account.status}>
                {STATUS[account.status] ?? "未知"}
              </span>
            </button>
            <UsageDetails usage={account.official_usage} />
            {account.status === "exhausted" && (
              <p className="settings-hint">
                预计恢复 {formatRecoveryTime(account.reset_unknown ? null : account.exhausted_until)} · 自动检测恢复后自动继续
              </p>
            )}
            <div className="settings-actions">
              <button type="button" disabled={saving} aria-label={`${account.enabled ? "禁用" : "解禁"} ${account.name}`}
                onClick={() => void change({ type: "enable", name: account.name, enabled: !account.enabled })}>
                {account.enabled ? "禁用" : "解禁"}
              </button>
              {remoteInvoke && <button type="button" className="ag-btn-primary" disabled={busy || !account.enabled} onClick={() => void accountAction(account, "device")}>手机授权</button>}
              <button type="button" className="ag-btn-primary" disabled={busy || !account.enabled} onClick={() => void accountAction(account, "login")}>{remoteInvoke ? "电脑登录" : account.logged_in ? "重新登录" : "登录"}</button>
              <button type="button" disabled={busy || !account.enabled || !account.logged_in} onClick={() => void accountAction(account, "probe")}>{probing === account.name ? "验证中…" : "验证可用"}</button>
              <button type="button" className="settings-link" aria-label={`管理 ${account.name}`} onClick={() => showQuota(account.name)}>
                管理账号<ChevronRight size={16} aria-hidden />
              </button>
            </div>
            {account.enabled && results[account.name] && <p role="status" className={results[account.name].success === false ? "codex-account-error" : "settings-hint"}>{results[account.name].detail}</p>}
            {account.enabled && results[account.name]?.code && <div className="settings-actions">
              <strong>{results[account.name].code}</strong>
              <button type="button" onClick={()=>void native("open_device_login").catch(e=>setMessage(String(e)))}>打开 OpenAI 授权页</button>
            </div>}
          </li>
        ))}
      </ul>
      <h2>Gemini / Antigravity 官方用量</h2>
      {pool?.gemini_usage && <p className="settings-hint" role="status">
        {pool.gemini_usage.error
          ? `查询失败，剩余额度未知。${pool.gemini_usage.error}`
          : stale ? "缓存已过期，请刷新用量" : "官方用量"} · 查询于 {formatRecoveryTime(pool.gemini_usage.checked_at)}
      </p>}
      {!pool?.gemini_usage?.error && <div className="account-list">
        {Array.from(groups.values()).map((group) => {
          const groupStatus = usageGroupQuotaStatus(
            pool?.gemini_usage?.windows,
            group,
            Boolean(stale || gemini?.error),
          );
          return <div className="account-row" key={group}>
            <button type="button" className="account-heading" onClick={() => showQuota(quotaGroupLabel(group), group)}>
              <strong>{quotaGroupLabel(group)}</strong>
              {groupStatus ? (
                <span className="account-state" data-status={groupStatus.status}>
                  {STATUS[groupStatus.status]}
                </span>
              ) : (
                <ChevronRight size={16} aria-hidden />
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
      </div>}
      <dialog ref={quotaDialog} className={dialogClass} aria-labelledby="quota-dialog-title" onClose={() => setQuotaTarget(null)} onClick={(e) => { if (e.target === e.currentTarget) quotaDialog.current?.close(); }}>
        <div className="ui-dialog-heading"><h2 id="quota-dialog-title">{quotaTarget?.name}</h2><button type="button" className="ui-control ui-close" autoFocus aria-label="关闭额度详情" onClick={() => quotaDialog.current?.close()}><X size={18} aria-hidden /></button></div>
        {quotaTarget && <UsageDetails usage={quotaTarget.group === undefined ? pool?.accounts.find((a) => a.name === quotaTarget.name)?.official_usage ?? null : pool?.gemini_usage ?? null} group={quotaTarget.group} />}
        {quotaTarget && quotaTarget.group === undefined && pool?.accounts.map((account, index) => account.name === quotaTarget.name ? (
            <div key={account.name} className="account-management">
              <h3>账号操作</h3>
              <div className="settings-actions">
              <label className="settings-switch">启用<Switch label="启用" checked={account.enabled} disabled={saving}
                onCheckedChange={enabled => void change({ type: "enable", name: account.name, enabled })} /></label>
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
            <Collapsible trigger="登录命令与目录">
              <p className="codex-account-path">{account.directory}</p>
              <label htmlFor={`codex-login-${index}`}>PowerShell 7 登录命令</label>
              <textarea id={`codex-login-${index}`} readOnly rows={3} value={account.login_command} />
            </Collapsible>
            </div>
        ) : null)}
      </dialog>
      <dialog ref={addDialog} className={dialogClass} aria-labelledby="add-account-title" onClick={(e) => { if (e.target === e.currentTarget) addDialog.current?.close(); }}>
        <div className="ui-dialog-heading"><h2 id="add-account-title">添加 Codex 账号</h2><button type="button" className="ui-control ui-close" aria-label="关闭添加账号" onClick={() => addDialog.current?.close()}><X size={18} aria-hidden /></button></div>
      <form onSubmit={(e) => { e.preventDefault(); void change({ type: "add", name }); }}>
        <div className="settings-field">
          <label htmlFor="codex-account-name">账号名称</label>
          <input id="codex-account-name" value={name} maxLength={48} required disabled={busy}
            onChange={(e) => setName(e.target.value)} placeholder="例如：工作账号" />
        </div>
        <div className="settings-actions">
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
