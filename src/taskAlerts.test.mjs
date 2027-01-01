import test from "node:test";
import assert from "node:assert/strict";
import { identity, jumpQueue, jumpReady, shareSnapshot, matchesAlert, matchesDetail, reconcile, resolveAlertClick, revealAlert, sameTarget, seekVisible, titles, waitForJumpSync } from "./taskAlerts.ts";
import { nextConnectionLoss, WorkspacePaused } from "./mobile/protocol.ts";

const row = (id,kind="completed",token="0") => ({id,kind,token,task:"T"+id,session:"s"});
test("定位计时只在首份快照和手机都就绪后开始", () => {
  const online = {ready:true,paused:false,offline:false};
  assert.equal(jumpReady(false,online),false);
  for (const change of [{ready:false},{paused:true},{offline:true}]) {
    assert.equal(jumpReady(true,{...online,...change}),false);
  }
  assert.equal(jumpReady(true,online),true);
  assert.equal(jumpReady(true),true);
  assert.equal(jumpReady(false),false);
});
test("热恢复同步与通知定位共用在途快照，完成或失败后重新读取", async () => {
  for (const clickFirst of [false,true]) {
    const calls = [];
    const snapshot = shareSnapshot(args=>new Promise((resolve,reject)=>calls.push({args,resolve,reject})));
    const resume = () => snapshot({sessionId:"other",count:4});
    const click = () => snapshot();
    const first = clickFirst ? click() : resume();
    const second = clickFirst ? resume() : click();
    assert.equal(calls.length,1);
    assert.equal(first,second);
    calls[0].resolve({alerts:[row("target")]});
    assert.equal((await second).alerts[0].id,"target");
    const recheck=click();
    calls[1].reject(new WorkspacePaused("paused"));
    await assert.rejects(recheck,WorkspacePaused);
    const retry=resume();
    assert.equal(calls[2].args.sessionId,"other");
    calls[2].resolve({});
    await retry;
  }
});
test("same task number opens the correct batch and acknowledges only a visible target", () => {
  const scrolled = [];
  const nodes = ["m","new"].map(alertMessage => ({
    dataset:{alertMessage}, scrollIntoView(){ scrolled.push(alertMessage); }
  }));
  for (const kind of ["completed","failed","interrupted","delivery","partial","rejected"]) {
    const old = {...row("old",kind),task:"T103",message:"m"};
    const rows = [old,{...row("next"),task:"T103",message:"new"}];
    let state = reconcile({seen:{},unread:[]},rows,true);
    for (const available of [nodes.slice(1),nodes]) {
      const read = revealAlert(old,available) ? [old] : [];
      state = reconcile(state.inbox,rows,true,read);
      assert.deepEqual(state.inbox.unread, available.length===1 ? ["old","next"] : ["next"]);
    }
    assert.deepEqual(scrolled.splice(0),["m"]);
    assert.equal(revealAlert({...old,message:null},nodes),false);
  }
});
test("parallel approval selects the exact prompt and never falls back to a reply or running card", () => {
  const selected = [];
  const nodes = [{alertRequest:"first"},{alertRequest:"second"},{alertMessage:"m"},{},{alertPaused:"T103"}]
    .map((dataset,i)=>({dataset,scrollIntoView(){ selected.push(i); }}));
  const target = {...row("103","approval"),message:"m",request:"first"};
  assert.equal(revealAlert(target,nodes),true);
  assert.equal(revealAlert({...target,request:"gone"},nodes),false);
  assert.equal(revealAlert({...target,kind:"takeover"},nodes),false);
  assert.deepEqual(selected,[0]);
});
test("history is silent, distinct outcomes and repeated approvals notify once", () => {
  let state = reconcile(null,[row("old")],true);
  assert.deepEqual(state.show,[]);
  for(const kind of [...Object.keys(titles),"approval"]) {
    const items = [row("1",kind,kind==="approval" ? "next" : "0")];
    state = reconcile(state.inbox,items,true);
    assert.deepEqual(state.show,[{...identity(items[0]),title:"新对话",body:titles[kind]}]);
    state = reconcile(state.inbox,items,true);
    assert.deepEqual(state.show,[]);
    assert.deepEqual(state.inbox.unread,["1"]);
  }
  const changed = reconcile(state.inbox,[row("1","approval","new")],true);
  assert.equal(changed.show.length,1);
  assert.deepEqual(changed.inbox.unread,["1"]);
});
test("opening one task preserves others, processing clears pending and zeroes the count", () => {
  const rows = [row("a","approval"),{...row("b","takeover"),pause:{batch:"b",step:1,revision:"r"}}];
  let state = reconcile(null,rows,true);
  assert.equal(state.inbox.unread.length,2);
  state = reconcile(state.inbox,rows,true,[rows[1]]);
  assert.deepEqual(state.clear,["b"]);
  state = reconcile(state.inbox,[rows[1]],true);
  assert.deepEqual(state.clear,["a"]);
  assert.equal(state.inbox.unread.length,0);
  assert.deepEqual(state.show,[]);
});
test("disabled switch clears badges and does not replay muted changes", () => {
  const initial = reconcile(null,[row("a","approval")],true);
  const disabled = reconcile(initial.inbox,[row("b")],false);
  assert.deepEqual(disabled.clear,["a"]);
  assert.equal(disabled.inbox.unread.length,0);
  assert.deepEqual(disabled.show,[]);
  assert.deepEqual(reconcile(disabled.inbox,[row("b")],true).show,[]);
});

test("待补邮件重启去重、更新再提示、结案清除",()=>{
  const notice=row("x","rejected","deadbeef");
  const first=reconcile(null,[notice],true);
  assert.deepEqual(first.show[0],{...identity(notice),title:"新对话",body:"待补邮件 · 尚未执行"});
  assert.deepEqual(reconcile(first.inbox,[notice],true).show,[]);
  assert.equal(reconcile(first.inbox,[{...notice,token:"abc"}],true).show.length,1);
  assert.deepEqual(reconcile(first.inbox,[],true).clear,["x"]);
});

test("两张暂停卡按批次、步骤和版本定向，过期目标不选中另一张", () => {
  const target = {...row("a","takeover"), pause:{batch:"b",step:2,revision:"v2"}};
  const hits = [];
  const node = (batch,rev) => ({dataset:{alertPaused:target.task,alertStep:"2",alertRevision:rev,alertBatch:batch},
    scrollIntoView(){hits.push(batch+rev);}});
  const old = [node("b","v1"),node("other","v2")];
  assert.equal(revealAlert(target,old),false);
  assert.equal(revealAlert(target,[...old,node("b","v2")]),true);
  assert.deepEqual(hits,["bv2"]);
});

test("通知把人话标题和审查结论分开发送，内部编号只用于关联", () => {
  const task = {...row("461"),title:"修复通知跳转",body:"审查未通过，请查看审查意见。"};
  const {show} = reconcile({seen:{},unread:[]},[task],true);
  assert.deepEqual(show,[{...identity(task),title:task.title,body:task.body}]);
});

const paused=(revision="r1")=>({...row("a","takeover","5"),pause:{batch:"batch",step:2,revision}});
test("另有会话时区分整会话删除、告警缺失和原暂停卡已更新",()=>{
  for (const scope of [undefined,"desk"]) {
    const clicked=identity(paused(),scope);
    const sessions=[{id:"other"}];
    assert.equal(resolveAlertClick(clicked,sessions,{deleted:true},scope),"deleted");
    assert.equal(resolveAlertClick(clicked,sessions,null,scope,"s"),"deleted");
    assert.equal(resolveAlertClick(clicked,sessions,null,scope),"stale");
    assert.equal(resolveAlertClick({...clicked,legacy:true},sessions,{deleted:true},scope),"stale");
    assert.equal(resolveAlertClick(clicked,sessions,{deleted:true},"different"),"stale");
    sessions.push({id:"s"});
    assert.equal(resolveAlertClick(clicked,sessions,paused("r2"),scope),"stale");
    assert.deepEqual(resolveAlertClick(clicked,sessions,paused(),scope),paused());
  }
});

test("首个断连错误尚未离线时保留队首，恢复后依序定位完成消息和暂停卡",async()=>{
  const a={...row("q"),message:"target-q"}, b=paused();
  const native=[identity(a,"desk"),identity(b,"desk")], opened=[], read=[];
  let connection=nextConnectionLoss(0,false);
  const loss=()=>{connection=nextConnectionLoss(connection.streak,true)};
  const queue=jumpQueue(async()=>native.shift(),jump=>{if(jump) opened.push(jump)},assert.fail);
  await queue.drain();
  const first=opened[0];
  for (const error of [{connectionLoss:true},new WorkspacePaused(),{connectionLoss:true}]) {
    if (!waitForJumpSync(error,loss)) queue.finishJump(first.seq);
    await queue.drain();
    assert.equal(connection.offline,connection.streak===2);
    assert.deepEqual(opened,[first]);
    assert.deepEqual(native,[identity(b,"desk")]);
  }
  assert.deepEqual(connection,{streak:2,offline:true});
  connection=nextConnectionLoss(connection.streak,false);
  for (const [index,item] of [a,b].entries()) {
    const active=opened[index];
    const target=resolveAlertClick(active.target,[{id:"s"}],item,"desk");
    assert.equal(target,item);
    const dataset=index ? {alertPaused:b.task,alertStep:"2",alertBatch:"batch",alertRevision:"r1"} : {alertMessage:a.message};
    assert.ok(revealAlert(target,[{dataset,scrollIntoView(){read.push(target.id)}}]));
    queue.finishJump(active.seq);
    await Promise.resolve();
  }
  assert.deepEqual(read,["q","a"]);
  assert.equal(waitForJumpSync({connectionLoss:false},assert.fail),false);
  assert.equal(waitForJumpSync(new Error("读取失败"),assert.fail),false);
});

test("同批额度巡检不重复弹窗，r1 迟到或残缺回执不清 r2",()=>{
  const first=paused(), next=paused("r2");
  let state=reconcile(null,[first],true);
  const receipt=state.show[0];
  state=reconcile(state.inbox,[next],true);
  assert.deepEqual(state.show,[]);
  for (const wrong of [receipt,{...next,legacy:true},{...next,pause:null},
    {...next,pause:{...next.pause,step:1}},{...next,pause:{...next.pause,batch:"other"}}]) {
    state=reconcile(state.inbox,[next],true,[wrong]);
    assert.deepEqual(state.inbox.unread,["a"]);
    assert.deepEqual(state.clear,[]);
  }
  state=reconcile(state.inbox,[next],true,[identity(next)]);
  assert.deepEqual(state.inbox.unread,[]);
  assert.deepEqual(state.clear,["a"]);
});

test("旧任务页只接受同一桌面、同一事件和暂停详情的完整证据",()=>{
  const target=identity(paused(),"desk");
  const meta={instance_id:"desk",alerts:[["a","takeover","5"]]};
  const data={id:"a",status:"paused",batch:"batch",expected:2,revision:"r1"};
  for(const changed of [{id:"a"},{...data,status:"completed"},{...data,batch:undefined},
    {...data,expected:1},{...data,revision:"r2"}]) assert.equal(matchesDetail(target,meta,changed),false);
  assert.equal(matchesDetail(target,{...meta,alerts:[["a","takeover","6"]]},data),false);
  assert.equal(matchesDetail(target,{...meta,instance_id:"other"},data),false);
  assert.equal(matchesDetail({...target,legacy:true},meta,data),false);
  assert.equal(matchesDetail({...target,kind:"completed"},meta,data),false);
  assert.equal(matchesDetail(target,meta,data),true);
  assert.equal(matchesDetail(target,meta,{...data,status:"quota"}),true);
  const version={b:data.batch,s:data.expected,r:data.revision};
  assert.equal(matchesDetail(target,{...meta,alert_targets:{a:version}},data),true);
  for(const mismatch of [{b:"other"},{s:3},{r:"r2"},{r:undefined}])
    assert.equal(matchesDetail(target,{...meta,alert_targets:{a:{...version,...mismatch}}},data),false);
});

test("渲染期间版本变化，即使原消息节点仍在也不滚动或读新版",()=>{
  for(const scope of [undefined,"desk"]) {
    const task={...row("a","completed","5"),message:"m"};
    const clicked=identity(task,scope);
    const frames=[], results=[];
    let latest=task;
    seekVisible(()=>{
      if(!matchesAlert(clicked,"s",latest,scope)) return "stale";
      if(latest!==task) assert.fail("版本已变化，不得继续定位");
    },result=>results.push(result),cb=>frames.push(cb),()=>{});
    frames.shift()();
    latest={...task,token:"6"};
    frames.shift()();
    assert.deepEqual(results,["stale"]);
    assert.equal(matchesAlert(clicked,"other",task,scope),false);
    assert.equal(matchesAlert(clicked,"s",undefined,scope),false);
  }
});

test("更新的消息、审批或不同手机绑定不能沿用原点击版本",()=>{
  for(const [kind,field] of [["approval","request"],["completed","message"],["delivery","message"]]){
    const source={...row("1",kind),[field]:"old",scope:"desk"};
    assert.ok(sameTarget(source,identity(source)));
    for(const change of [{scope:"other"},{token:"2"},{legacy:true},{[field]:"new"},{[field]:null}])
      assert.equal(sameTarget(source,{...source,...change}),false);
  }
});

test("串行消费两次点击，A 慢加载、过期、无节点或删除均放行 B，迟到回调无效",async()=>{
  for (const outcome of ["matched","stale","unlocatable","deleted"]) {
    const a=paused(), b={...row("b"),message:"m"};
    const native=[a,b], opened=[], ack=[], frames=[];
    const queue=jumpQueue(async()=>native.shift(),jump=>{ if(jump) opened.push(jump) },assert.fail);
    await Promise.all([queue.drain(),queue.drain()]);
    const first=opened[0];
    assert.equal(first.target,a);
    assert.ok(sameTarget(first.target,a));
    await queue.drain();
    assert.deepEqual(native,[b]);
    let tries=0;
    const latest=outcome==="stale" ? paused("r2") : a;
    const node={dataset:{alertPaused:a.task,alertBatch:"batch",alertStep:"2",alertRevision:"r1"},
      scrollIntoView(){ack.push("a")}};
    seekVisible(()=>{
      tries++;
      if (!sameTarget(first.target,latest)) return "stale";
      if (outcome==="deleted") return "deleted";
      if (revealAlert(a,tries===1 || outcome==="unlocatable" ? [] : [node])) return "matched";
    },result=>{
      assert.equal(result,outcome);
      queue.finishJump(first.seq);
    },f=>frames.push(f),()=>{});
    while(frames.length) frames.shift()();
    await Promise.resolve();
    assert.equal(tries,outcome==="unlocatable" ? 6 : outcome==="matched" ? 2 : 1);
    const second=opened[1];
    assert.equal(second.target,b);
    queue.finishJump(first.seq);
    assert.ok(revealAlert(b,[{dataset:{alertMessage:"m"},scrollIntoView(){ack.push("b")}}]));
    queue.finishJump(second.seq);
    assert.deepEqual(ack,outcome==="matched" ? ["a","b"] : ["b"]);
    assert.equal(opened.length,2);
  }
});

test("空队列出队期间到来的新点击不会漏掉，隐藏分支不能标已读",async()=>{
  let resolveFirst, calls=0;
  const hit=[];
  const target={...row("x"),message:"m"};
  const q=jumpQueue(()=>++calls===1?new Promise(r=>{resolveFirst=r}):Promise.resolve(target),
    jump=>hit.push(jump),assert.fail);
  const empty=q.drain();
  void q.drain();
  resolveFirst(null);
  await empty;
  assert.deepEqual(hit,[{seq:1,target}]);
  assert.equal(revealAlert(target,[{dataset:{alertMessage:"m"},getClientRects:()=>[],scrollIntoView:assert.fail}]),false);
});

test("冷启动没有收到渲染帧时，截止前仍核对可见节点和原版本，迟到帧不能重复定位",async()=>{
  await Promise.all(["matched","stale",undefined].map(async expected=>{
    let late, checks=0;
    const result=await new Promise(resolve=>{
      seekVisible(()=>{checks++;return expected},resolve,cb=>{late=cb;return 1},()=>{});
    });
    assert.equal(result,expected ?? "unlocatable");
    late();
    assert.equal(checks,1);
  }));
});
