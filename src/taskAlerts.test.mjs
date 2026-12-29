import test from "node:test";
import assert from "node:assert/strict";
import { reconcile, revealAlert, titles } from "./taskAlerts.ts";

const row = (id,kind="completed",token="0") => ({id,kind,token,task:"T"+id,session:"s"});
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
      const read = revealAlert(old,available) ? [old.id] : [];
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
  assert.equal(revealAlert({...target,kind:"takeover"},nodes),true);
  assert.deepEqual(selected,[0,4]);
});
test("history is silent, distinct outcomes and repeated approvals notify once", () => {
  let state = reconcile(null,[row("old")],true);
  assert.deepEqual(state.show,[]);
  for(const kind of [...Object.keys(titles),"approval"]) {
    const items = [row("1",kind,kind==="approval" ? "next" : "0")];
    state = reconcile(state.inbox,items,true);
    assert.deepEqual(state.show,[["1","新对话",titles[kind]]]);
    state = reconcile(state.inbox,items,true);
    assert.deepEqual(state.show,[]);
    assert.deepEqual(state.inbox.unread,["1"]);
  }
  const changed = reconcile(state.inbox,[row("1","approval","new")],true);
  assert.equal(changed.show.length,1);
  assert.deepEqual(changed.inbox.unread,["1"]);
});
test("opening one task preserves others, processing clears pending and zeroes the count", () => {
  const rows = [row("a","approval"),row("b","takeover")];
  let state = reconcile(null,rows,true);
  assert.equal(state.inbox.unread.length,2);
  state = reconcile(state.inbox,rows,true,["b"]);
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
  assert.deepEqual(first.show[0],["x","新对话","待补邮件 · 尚未执行"]);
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
  assert.deepEqual(show,[[task.id,task.title,task.body]]);
});
