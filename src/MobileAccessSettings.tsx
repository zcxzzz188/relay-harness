import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import "./mobileAccess.css";

type Status = {
  can_manage: boolean;
  addresses: string[]; running: boolean; port: number; ip: string | null;
  host: string | null; ticket: number | null; error: string | null;
  pending: { id: string; name: string; code: string } | null;
  device: { id: string; permissions: string[]; expires: number } | null;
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

export function MobileAccessSettings() {
  const [status, setStatus] = useState<Status>();
  const [ip, setIp] = useState("");
  const [host, setHost] = useState("");
  const [qr, setQr] = useState<Code>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [tasks, setTasks] = useState(false);
  const [accounts, setAccounts] = useState(false);
  const sequence = useRef(0);
  const locked = useRef(false);

  async function run(action: string, args = {} , poll = false) {
    if (locked.current) return;
    const serial = ++sequence.current;
    if (!poll) { locked.current = true; setBusy(true); setError(""); }
    try {
      const call = <T,>(command: object) => invoke<T>("mobile_access", { command });
      if (action === "pair") {
        setQr(await call<Code>({ action }));
        action = "status";
      }
      const next = await call<Status>({ action, ...args });
      if (serial !== sequence.current) return;
      setStatus(next);
      if (!next.ticket) setQr(undefined);
      if (!poll && action === "status" && !status) {
        setIp(next.ip ?? next.addresses[0] ?? "");
        setHost(next.host && next.host !== next.ip ? next.host : "");
      }
    } catch (e) { if (serial === sequence.current) setError(String(e)); }
    finally { if (!poll) { locked.current = false; setBusy(false); } }
  }
  useEffect(() => { void run("status"); }, []);
  useEffect(() => {
    if (!status?.running) return;
    const id = window.setInterval(() => void run("status", {}, true), 1200);
    return () => clearInterval(id);
  }, [status?.running]);
  const pending = status?.pending, device = status?.device;
  useEffect(() => { setAccounts(false); setTasks(false); }, [pending?.id]);
  const remaining = qr ? qr.expires - Math.floor(Date.now()/1000) : 0;
  return <section className="ag-card phone-access">
    <div className="section-title">手机访问</div>
    {(error || status?.error) && <p role="alert">{error || status?.error}</p>}
    {status?.can_manage && <fieldset disabled={busy}>
      {status.running ? <>
        <div className="phone-row">
          <strong>已开启 · {status.host}:{status.port}</strong>
          <button onClick={() => run("disable")}>关闭访问</button>
        </div>
        <p>只允许可信手机访问此端口。请用防火墙和 Tailscale 访问规则限制来源。</p>
        <div className="phone-row">
          <button className="ag-btn-primary" onClick={() => run("pair")}>{qr || pending ? "重新生成二维码" : "配对手机"}</button>
          {(qr || pending) && <button onClick={() => run("cancel")}>取消配对</button>}
        </div>
        {qr && remaining > 0 && !pending && <div className="phone-qr">
          <PairImage pixels={qr.pixels} />
          <p>用 Harness 手机端扫码。{remaining} 秒后失效，请勿转发。</p>
        </div>}
        {pending && <div role="group" aria-label="待确认的手机">
          <p>{pending.name} 请求配对。请核对手机上的确认码 <strong>{pending.code}</strong>。</p>
          {device && <p>批准后会替换当前手机。</p>}
          <div className="phone-row">
            <label><input type="checkbox" checked disabled />查看</label>
            <label><input type="checkbox" checked={tasks} onChange={e => setTasks(e.target.checked)} />任务控制</label>
            <label><input type="checkbox" checked={accounts} onChange={e => setAccounts(e.target.checked)} />账号调整</label>
          </div>
          <div className="phone-row">
            <button className="ag-btn-primary" onClick={() => run("decide", { request: pending.id, approve: true, tasks, accounts })}>确认码一致，批准</button>
            <button onClick={() => run("decide", { request: pending.id, approve: false, tasks: false, accounts: false })}>拒绝</button>
          </div>
        </div>}
      </> : <>
        <p>已关闭。优先选择 Tailscale，也可使用可信局域网。只监听所选地址的 {status.port} 端口。</p>
        <div className="phone-row">
          <select aria-label="私网地址" value={ip} onChange={e => {setIp(e.target.value); setHost("");}}>
            {!status.addresses.includes(ip) && <option value={ip} disabled>请选择可用私网地址</option>}
            {status.addresses.map(a => <option key={a} value={a}>{isTail(a) ? "Tailscale 地址段" : "局域网"} · {a}</option>)}
          </select>
          {isTail(ip) && <input aria-label="MagicDNS 名称" placeholder="可选，完整 .ts.net 名称" value={host} onChange={e => setHost(e.target.value)} />}
          <button className="ag-btn-primary" disabled={!status.addresses.includes(ip)} onClick={() => run("enable", {ip,host})}>开启访问</button>
          <button onClick={() => run("status")}>刷新</button>
          {(status.error || device) && <button onClick={() => run("disable")}>保存关闭状态</button>}
        </div>
      </>}
      {device && <>
        <p>手机 {device.id.slice(0,8)} · {new Date(device.expires*1000).toLocaleDateString()} 到期</p>
        <div className="phone-row">
          <span>查看</span>
          {device.permissions.filter(p => p !== "view").map(scope =>
            <button key={scope} onClick={() => run("downgrade", {device:device.id,scope})}>移除{labels[scope as keyof typeof labels]}</button>)}
          <button onClick={() => run("revoke", {device:device.id})}>撤销设备</button>
        </div>
      </>}
    </fieldset>}
  </section>;
}
