import { useEffect, useRef, useState } from "react";
import { invoke as native } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./mobileAccess.css";

type Status = {
  can_manage: boolean; lan_enabled: boolean;
  addresses: string[]; running: boolean; port: number; ip: string | null;
  host: string | null; ticket: number | null; error: string | null;
  pending: { id: string; name: string; code: string } | null;
  device: { id: string; permissions: string[]; expires: number } | null;
  remote: {
    enabled: boolean; online: boolean; relay_url: string; instance: string; room: string;
    public_key: string; renew: boolean; activating: boolean; ticket: number | null;
    pending: Status["pending"]; device: (NonNullable<Status["device"]> & { retired: boolean }) | null;
  } | null;
};
type Code = { pixels: string; expires: number };
const labels = { view: "查看", tasks: "任务控制", accounts: "账号调整" };
const isTail = (ip: string) => ip.startsWith("100.") && +ip.split(".")[1] >= 64 && +ip.split(".")[1] <= 127;

function PairImage({ pixels }: { pixels: string }) {
  const size = Math.sqrt(pixels.length);
  const canvas = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const ctx = canvas.current!.getContext("2d")!;
    ctx.fillStyle = "#fff";
    ctx.fillRect(0, 0, ctx.canvas.width, ctx.canvas.height);
    ctx.fillStyle = "#000";
    for (let i = 0; i < pixels.length; i++) {
      if (pixels[i] === "1") ctx.fillRect((4 + i % size) * 4, (4 + Math.floor(i / size)) * 4, 4, 4);
    }
  }, [pixels, size]);
  return <canvas ref={canvas} aria-label="手机配对二维码" width={(size+8)*4} height={(size+8)*4} />;
}

export function MobileAccessSettings({remoteInvoke,canPair=true}:{remoteInvoke?:typeof native;canPair?:boolean}) {
  const invoke=remoteInvoke??native;
  const [status, setStatus] = useState<Status>();
  const [ip, setIp] = useState("");
  const [host, setHost] = useState("");
  const [relay, setRelay] = useState("");
  const [legacy, setLegacy] = useState(false);
  const [qr, setQr] = useState<Code>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [tasks, setTasks] = useState(true);
  const [accounts, setAccounts] = useState(false);
  const sequence = useRef(0);
  const locked = useRef(false);
  const polling = useRef(false);

  async function run(action: string, args = {} , poll = false) {
    if (locked.current || (poll && (polling.current || document.hidden))) return;
    if (poll) polling.current = true;
    const serial = ++sequence.current;
    if (!poll) { locked.current = true; setBusy(true); setError(""); }
    try {
      const call = <T,>(command: object) => invoke<T>("mobile_access", { command });
      if (action === "pair" || action === "remote_pair") {
        setQr(undefined);
        setQr(await call<Code>({ action }));
        action = "status";
      }
      const next = action === "grant_tasks" && !remoteInvoke
        ? await native<Status>("grant_mobile_tasks", args)
        : await call<Status>({ action, ...args });
      if (serial !== sequence.current) return;
      setStatus(next);
      if (!next.ticket && !next.remote?.ticket) setQr(undefined);
      if (!poll && action === "status" && !status) {
        setIp(next.ip ?? next.addresses[0] ?? "");
        setHost(next.host && next.host !== next.ip ? next.host : "");
        setRelay(next.remote?.relay_url ?? "");
        setLegacy(next.running);
      }
    } catch (e) { if (serial === sequence.current) setError(String(e)); }
    finally { if (poll) polling.current = false; else { locked.current = false; setBusy(false); } }
  }
  useEffect(() => { void run("status"); }, []);
  useEffect(() => {
    if (!status?.running && !status?.remote?.enabled) return;
    const id = window.setInterval(() => void run("status", {}, true), remoteInvoke?4000:1200);
    if(remoteInvoke) return ()=>clearInterval(id);
    const unlisten = listen("remote-pending", () => void run("status", {}, true));
    return () => { clearInterval(id); void unlisten.then(stop => stop()); };
  }, [status?.running, status?.remote?.enabled]);
  const remote = status?.remote;
  const lan = !!status?.running || (legacy && !remote?.enabled);
  const pending = lan ? status?.pending : remote?.pending, device = lan ? status?.device : remote?.device;
  const activeDevice = device && device.expires > Date.now()/1000 &&
    (lan ? status?.running : remote?.enabled && !remote.device?.retired);
  const decide = (approve: boolean) => pending && run(lan ? "decide" : "remote_decide", {
    request: pending.id, ...(!lan && {code: pending.code}), approve, tasks: approve && tasks, accounts: approve && accounts
  });
  useEffect(() => { setAccounts(false); setTasks(true); }, [pending?.id]);
  const remaining = qr ? qr.expires - Math.floor(Date.now()/1000) : 0;
  return <section className="ag-card phone-access">
    <div className="section-title">手机访问</div>
    {remoteInvoke && <p>临时离线请在连接页点“断开连接”，可从手机重新连接。关闭电脑访问后，需要在电脑上重新开启。</p>}
    {(error || status?.error) && <p role="alert">{error || status?.error}</p>}
    {status?.can_manage && <fieldset disabled={busy}>
      {!status.running && !remote?.enabled && <button onClick={() => setLegacy(!lan)}>
        {lan ? "返回远程连接" : "使用局域网兼容模式"}
      </button>}
      {!lan && <>
        {!remote?.enabled && <div className="phone-row">
          <input aria-label="中继地址" value={relay} placeholder="wss://域名/relay/v2" onChange={e => setRelay(e.target.value)} />
          <button disabled={!relay} onClick={() => run("remote_configure", {url:relay})}>
            {remote?.renew && relay === remote.relay_url ? "更新证书并重新配对" : "保存中继配置"}
          </button>
        </div>}
        {!remote && <p>尚未配置中继。远程配对时可在批准时选择任务和账号权限。</p>}
        {remote && <>
          <p>桌面 {remote.instance.slice(0,8)} · {remote.relay_url}</p>
          <details><summary>中继登记信息</summary>
            <p>房间 {remote.room}</p><p style={{overflowWrap:"anywhere"}}>验签公钥 {remote.public_key}</p>
          </details>
          {remote.renew && <p role="alert">远程证书已到期或将在 30 天内到期。请关闭远程访问，更新证书并重新扫码。</p>}
          <div className="phone-row">
            {remote.enabled && <strong>{remote.online ? "远程已连接" : "等待中继登记确认"}</strong>}
            {(!remote.enabled || (!remote.online && status.error)) &&
              <button disabled={relay !== remote.relay_url} onClick={() => run("remote_enable")}>{remote.enabled ? "重新连接" : "启用远程"}</button>}
            {remote.enabled && <button onClick={() => {
              if (window.confirm("关闭将作废远程设备授权和配对码。继续关闭？")) void run("remote_disable");
            }}>关闭远程访问</button>}
          </div>
          {remote.activating && <p role="status">已批准，等待手机激活。激活前保留原设备。</p>}
          {remote.device?.retired && <p>旧连接授权已作废，请重新扫码确认保留的权限。</p>}
        </>}
      </>}
      {(lan ? status.running : remote?.online) ? <>
        {lan && <>
        <div className="phone-row">
          <strong>已开启 · {status.host}:{status.port}</strong>
          <button onClick={() => run("disable")}>关闭访问</button>
        </div>
        <p>只允许可信手机访问此端口。请用防火墙和 Tailscale 访问规则限制来源。</p>
        </>}
        <div className="phone-row">
          {!canPair?<p>请在已授权任务和账号管理的设备或电脑上配对新手机。</p>:<button className="ag-btn-primary" onClick={() => run(lan ? "pair" : "remote_pair")}>{qr || pending ? "重新生成二维码" : "配对手机"}</button>}
          {(qr || pending || (!lan && remote?.activating)) && <button onClick={() => run(lan ? "cancel" : "remote_cancel")}>取消配对</button>}
        </div>
        {qr && remaining > 0 && !pending && <div className="phone-qr">
          <PairImage pixels={qr.pixels} />
          <p>用 Harness 手机端扫码。{remaining} 秒后失效，请勿转发。</p>
        </div>}
        {canPair && pending && <div role="group" aria-label="待确认的手机">
          <p>{pending.name} 请求配对。请核对手机上的确认码 <strong>{pending.code}</strong>。</p>
          {device && <p>{lan ? "批准" : "手机激活"}后会替换当前手机。</p>}
          <div className="phone-row">
            <label><input type="checkbox" checked disabled />查看项目、会话、任务、交付文件、额度和基本设置</label>
            <label><input type="checkbox" checked={tasks} onChange={e => setTasks(e.target.checked)} />任务控制（派发、追加要求、审批、打断、暂停与接手）</label>
            <label><input type="checkbox" checked={accounts} onChange={e => setAccounts(e.target.checked)} />账号调整、配置与设置</label>
          </div>
          <div className="phone-row">
            <button className="ag-btn-primary" onClick={() => decide(true)}>确认码一致，{tasks ? "批准任务控制" : accounts ? "批准查看和账号调整" : "仅批准查看"}</button>
            <button onClick={() => decide(false)}>拒绝</button>
          </div>
        </div>}
      </> : lan && <>
        <p>已关闭。优先选择 Tailscale，也可使用可信局域网。只监听所选地址的 {status.port} 端口。</p>
        <div className="phone-row">
          <select aria-label="私网地址" value={ip} onChange={e => {setIp(e.target.value); setHost("");}}>
            {!status.addresses.includes(ip) && <option value={ip} disabled>请选择可用私网地址</option>}
            {status.addresses.map(a => <option key={a} value={a}>{isTail(a) ? "Tailscale 地址段" : "局域网"} · {a}</option>)}
          </select>
          {isTail(ip) && <input aria-label="MagicDNS 名称" placeholder="可选，完整 .ts.net 名称" value={host} onChange={e => setHost(e.target.value)} />}
          <button className="ag-btn-primary" disabled={!status.addresses.includes(ip)} onClick={() => run("enable", {ip,host})}>开启访问</button>
          <button onClick={() => run("status")}>刷新</button>
          {(status.lan_enabled || status.error || device) && <button onClick={() => run("disable")}>保存关闭状态</button>}
        </div>
      </>}
      {device && <>
        <p>已配对手机 {device.id.slice(0,8)} · {new Date(device.expires*1000).toLocaleDateString()} 到期</p>
        <div className="phone-row">
          <span>查看</span>
          {!remoteInvoke && activeDevice && !device.permissions.includes("tasks") &&
            <button className="ag-btn-primary" onClick={() => run("grant_tasks", {device:device.id,remote:!lan})}>授予任务控制</button>}
          {device.permissions.filter(p => p !== "view").map(scope =>
            <button key={scope} onClick={() => run(lan ? "downgrade" : "remote_change", {device:device.id,scope})}>移除{labels[scope as keyof typeof labels]}</button>)}
          <button onClick={() => run(lan ? "revoke" : "remote_change", {device:device.id})}>撤销设备</button>
        </div>
        {!remoteInvoke && activeDevice &&
          <p>{device.permissions.includes("tasks") ? "已授权任务控制，手机刷新后即可派发、追加或打断任务。" : "授予后，这台手机可以在电脑上派发、追加、审批和打断任务，无需重新扫码。"}</p>}
      </>}
    </fieldset>}
  </section>;
}
