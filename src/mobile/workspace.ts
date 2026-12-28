import { invoke as native } from "@tauri-apps/api/core";
import { messages, type Connection } from "./main";

type Page = {workspace:string; more:boolean; waiting:boolean;total?:number};
import { WorkspacePaused } from "./protocol";
export class WorkspaceProtocolError extends Error {
  constructor(readonly duringUpload:boolean) { super(messages.incompatible); }
}
const delay=(ms:number)=>new Promise(resolve=>setTimeout(resolve,ms));
function encode(bytes:Uint8Array) {
  let s="";
  for(let i=0;i<bytes.length;i+=8192) s+=String.fromCharCode(...bytes.subarray(i,i+8192));
  // Keep Android JSONObject from escaping solidus inside the nested payload.
  return btoa(s).replaceAll("/", "_");
}
function key() {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)),b=>b.toString(16).padStart(2,"0")).join("");
}

// One request in flight per native connection. Only poll an accepted operation,
// never reissue a write if a response is lost.
export function desktopBridge(exit:(state:Connection)=>void) {
  let queue=Promise.resolve();
  let closed=false;
  async function run(cmd:string,args:object) {
    if(cmd==="check_mobile_update") return native(cmd);
    const id=key();
    const bytes=new TextEncoder().encode(JSON.stringify({cmd,...args}));
    let deadline = Date.now() + 40000;
    async function request(offset:number,data="",more=false) {
      for(;;) {
        if(closed || document.hidden) throw new WorkspacePaused("连接已暂停，请回到前台重试");
        if(Date.now() > deadline) throw Error("桌面响应超时，请点击刷新重试");
        const query={operation:"workspace",key:id,payload:JSON.stringify({offset,data,more})};
        const r=await native<Connection & {page?:{data:Page}}>("connection",{action:"tasks",query});
        if(r.page?.data) return r.page.data;
        if(r.state==="busy") {await delay(300);continue}
        if(r.state==="limited") {
          const wait = (r.retry_after||60)*1000;
          if (Date.now() + wait > deadline) throw Error(messages.limited);
          await delay(wait);
          continue;
        }
        if(["revoked","unpaired","forbidden","unauthorized","incompatible"].includes(r.state)) exit(r);
        // Only a rejected input chunk proves the command was never submitted.
        // Empty requests poll an operation that may already have run.
        if(r.state==="incompatible") throw new WorkspaceProtocolError(data.length>0);
        throw Error(messages[r.state]||"未收到桌面回执，请先核对操作结果");
      }
    }
    let page:Page;
    let sent=0;
    do {
      const part=bytes.subarray(sent,sent+240000);
      deadline = Date.now() + 40000;
      page=await request(sent,encode(part),sent+part.length<bytes.length);
      sent+=part.length;
    } while(sent<bytes.length);
    if(cmd==="open_attachment" && page.total!=null) {
      const name=(args as {filePath:string}).filePath.split(/[\\/]/).pop();
      const total=page.total, fileKey=id+key();
      for(let offset=0;;) {
        await native("open_return_file",{name,total,key:fileKey,offset,chunk:page.workspace});
        if(!page.more) return;
        offset+=page.workspace.length/4*3;
        deadline = Date.now() + 40000;
        page=await request(offset);
      }
    }
    const decoder=new TextDecoder();
    let text="",offset=0;
    deadline = Date.now() + 40000;
    for(;;) {
      if(page.waiting) {
        if (Date.now() > deadline) throw Error("桌面处理超时，请点击刷新重试");
        await delay(1000);
      }
      else {
        const block=Uint8Array.from(atob(page.workspace),c=>c.charCodeAt(0));
        text+=decoder.decode(block,{stream:page.more});
        offset+=block.length;
        if(!page.more) break;
        deadline = Date.now() + 40000;
      }
      page=await request(offset);
    }
    const result=JSON.parse(text);
    if(result.error) throw Error(result.error);
    return result.value;
  }
  const invoke:typeof native=(cmd,args)=>{
    const task=queue.then(()=>run(cmd,args||{}));
    queue=task.then(()=>{},()=>{});
    return task;
  };
  return {invoke,close:()=>{closed=true}};
}
