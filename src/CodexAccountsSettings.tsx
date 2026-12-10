import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

interface Account {
  name: string;
  enabled: boolean;
  directory: string;
  status: "not_logged_in" | "available" | "exhausted" | "disabled";
  exhausted_until: number | null;
  login_command: string;
}

const STATUS = { not_logged_in: "未登录", available: "可用", exhausted: "额度耗尽", disabled: "已禁用" };

export function CodexAccountsSettings() {
  const [accounts, setAccounts] = useState<Account[] | null>(null);
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");

  useEffect(() => {
    let active = true;
    const refresh = () => {
      void invoke<Account[]>("codex_account_pool", { action: null })
        .then((rows) => { if (active) setAccounts(rows); })
        .catch((err) => { if (active) setMessage(String(err)); });
    };
    refresh();
    const timer = window.setInterval(refresh, 5000);
    return () => { active = false; window.clearInterval(timer); };
  }, []);

  async function change(action: Record<string, unknown>) {
    setBusy(true);
    setMessage("");
    try {
      setAccounts(await invoke<Account[]>("codex_account_pool", { action }));
      if (action.type === "add") setName("");
      setMessage(action.type === "sync" ? "已单向同步主配置和 skills" : "已保存");
    } catch (err) {
      setMessage(String(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <section className="ag-card" aria-label="Codex 账号池" aria-busy={busy}>
      <div className="section-title">Codex 账号池</div>
      <p>按列表顺序选择可用账号，额度耗尽后自动切号续跑。未配置账号时使用原有默认登录。</p>
      <p>登录状态依据本地登录文件判断，不在线预查额度；预计恢复后自动重新参与选号。</p>
      <p>账号登录独立；新增时复制主 config.toml 和 skills，主环境更新后点击对应账号的“同步配置与 skills”。更改立即保存，移除仅移出账号池，登录目录保留。</p>
      <form onSubmit={(e) => { e.preventDefault(); void change({ type: "add", name }); }}>
        <div className="form-row">
          <label htmlFor="codex-account-name">账号名称</label>
          <input id="codex-account-name" value={name} maxLength={48} required
            onChange={(e) => setName(e.target.value)} placeholder="例如：工作账号" />
        </div>
        <div className="form-actions">
          <button type="submit" className="ag-btn-primary" disabled={busy || !name.trim()}>添加账号</button>
        </div>
      </form>
      {accounts === null ? <p>正在读取账号池…</p> : accounts.length === 0 ? <p>尚未配置账号，当前使用默认 Codex 环境。</p> : null}
      {accounts?.map((account, index) => (
        <fieldset key={account.name} disabled={busy} className="codex-account">
          <legend>{index + 1}. {account.name} — {STATUS[account.status]}</legend>
          {account.status === "exhausted" && account.exhausted_until && (
            <p>预计恢复：{new Date(account.exhausted_until * 1000).toLocaleString()}</p>
          )}
          <p className="codex-account-path">{account.directory}</p>
          <div className="form-actions">
            <label><input type="checkbox" checked={account.enabled}
              onChange={(e) => void change({ type: "enable", name: account.name, enabled: e.target.checked })} /> 启用</label>
            <button type="button" disabled={busy || index === 0} onClick={() => void change({ type: "move", name: account.name, delta: -1 })} aria-label={`上移 ${account.name}`}>上移</button>
            <button type="button" disabled={busy || index === accounts.length - 1} onClick={() => void change({ type: "move", name: account.name, delta: 1 })} aria-label={`下移 ${account.name}`}>下移</button>
            <button type="button" onClick={() => void change({ type: "sync", name: account.name })}>同步配置与 skills</button>
            <button type="button" disabled={busy || !account.exhausted_until} onClick={() => void change({ type: "restore", name: account.name })}>提前恢复</button>
            <button type="button" onClick={() => void change({ type: "remove", name: account.name })}>移除</button>
          </div>
          <label htmlFor={`codex-login-${index}`}>PowerShell 7 登录命令（用户自行登录）</label>
          <textarea id={`codex-login-${index}`} readOnly rows={3} value={account.login_command} />
          <button type="button" onClick={() => {
            void navigator.clipboard.writeText(account.login_command)
              .then(() => setMessage("登录命令已复制；登录完成后状态会自动刷新"))
              .catch((err) => setMessage(`复制失败，可直接选择上方命令：${String(err)}`));
          }}>复制登录命令</button>
        </fieldset>
      ))}
      <p role="status" aria-live="polite">{message}</p>
    </section>
  );
}
