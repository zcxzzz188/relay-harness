import test from "node:test";
import assert from "node:assert/strict";
import { loopActions, applyProgress, commandGroupLabel, commandSummary, currentCommand, contextDisplay, modelLabel, replyModel, cleanReply, contextView, displayTitle, matchesSession, messageText, eventLabel, foldState, thoughtSections, systemText } from "./progress.ts";

const gemini = {agent:"Gemini", accuracy:"ExactOfficial", used_tokens:20000, limit_tokens:100000,
  source:"agy_acp_usage_update", isolated:false, breakdown:{reference_total_tokens:90000}};
const codex = {agent:"Gpt", accuracy:"ExactOfficial", used_tokens:55000, limit_tokens:100000,
  source:"codex_rollout", isolated:false};
test("window exceeded survives live and historical text estimates on both clients", () => {
  const usage = {agent:"Gpt",source:"unavailable",accuracy:"Unknown",reason_code:"context_window_exceeded"};
  const session = {allowed_agents:["Gpt"],context_usage:{Gpt:usage}};
  for (const mobile of [true,false]) for (const runs of [[],[{agent:"Gpt",context_usage:usage}]]) {
    const view=contextView(session.allowed_agents,session,[{sender:"Gpt",content:"older response"}],runs);
    assert.equal(view[0].usage,usage);
    assert.equal(contextDisplay(view[0]).detail,"暂无数据");
  }
});

const resident = {allowed_agents:["Gpt","Gemini"], context_usage:{Gemini:gemini, Gpt:codex}};

test("上下文增量单独更新，不破坏事件和审批，迟到、空变体和未知变体不重建运行", () => {
  const run = {run_id:"r",agent:"Gemini",events:[{id:"a"}],pending_approval:{request_id:"1"}};
  const runs = [run];
  const next = applyProgress(runs, ["r", {context_usage:gemini}]);
  assert.equal(next[0].context_usage,gemini);
  assert.equal(next[0].events,run.events);
  assert.equal(next[0].pending_approval,run.pending_approval);
  for (const change of [{future:1},null,{event:null}]) assert.equal(applyProgress(next,["r",change]),next);
  assert.equal(applyProgress(next,["late",{context_usage:codex}]),next);
});

test("双准入固定左右，步骤切换和并行不会借用另一个成员的窗口", () => {
  const view = (runs=[],messages=[]) => contextView(["Gemini","Gpt"],resident,messages,runs);
  assert.deepEqual(view().map(e=>e.agent),["Gpt","Gemini"]);
  for (const runs of [[],[{agent:"Gemini",context_usage:gemini}],
      [{agent:"Gpt",context_usage:codex},{agent:"Gemini",context_usage:gemini}]]) {
    assert.deepEqual(view(runs).map(e=>contextDisplay(e).percent),[55,20]);
  }
  const run={agent:"Gpt",run_id:"r",context_usage:{...codex,accuracy:"EstimatedLocal"}};
  assert.deepEqual(view([run]).map(e=>contextDisplay(e).percent),[undefined,20]);
  const next=applyProgress([run],["r",{context_usage:{...codex,used_tokens:42000}}]);
  assert.deepEqual(view(next).map(e=>contextDisplay(e).percent),[42,20]);
  assert.deepEqual(view([run,run]).map(e=>contextDisplay(e).percent),[undefined,20]);
  const isolated={...gemini,isolated:true,used_tokens:16000};
  const msg={sender:"Gemini",turn_meta:{context_usage:isolated}};
  assert.deepEqual(view([],[msg]).map(e=>contextDisplay(e).percent),[55,16]);
  assert.deepEqual(view([],[{...msg,turn_meta:{...msg.turn_meta,superseded:true}}]).map(e=>contextDisplay(e).percent),[55,20]);
});

test("单准入和新会话不从文本推测用量", () => {
  for (const agent of ["Gpt","Gemini"]) {
    const only=contextView([agent],resident,[],[]);
    assert.equal(only.length,1);
    assert.equal(only[0].agent,agent);
    assert.equal(contextDisplay(only[0]).percent,agent==="Gpt"?55:20);
    const empty=contextView([agent],null,[{sender:agent,content:"旧回复"}],[]);
    assert.equal(contextDisplay(empty[0]).detail,"暂无数据");
  }
});

test("缺数、估算、过期或来源错误不显示百分比，缺上限保留实报的用量", () => {
  const show = delta => contextDisplay({agent:"Gpt",usage:{...codex,...delta}});
  for (const delta of [{accuracy:"Unknown"},{accuracy:"EstimatedLocal"},{accuracy:"EstimatedOfficial"},
    {source:"unavailable"},{stale_from_previous_turn:true},{used_tokens:-1},{limit_tokens:0},
    {reason_code:"context_window_exceeded"},{compacted:true},{agent:"Gemini"},{source:"agy_acp_usage_update"}]) {
    assert.deepEqual(show(delta),{percent:undefined,detail:"暂无数据"});
  }
  assert.equal(show({accuracy:"UsageOnlyNoLimit"}).detail,"55K / 上限暂无数据");
  assert.equal(show({used_tokens:20}).detail,"<1% · <0.1K / 100K");
  assert.equal(show({used_tokens:0}).detail,"0% · 0K / 100K");
  assert.equal(show({used_tokens:109400,limit_tokens:258400}).detail,"42% · 109.4K / 258.4K");
  assert.equal(contextDisplay({agent:"Gemini",usage:{...gemini,used_tokens:169200,limit_tokens:1048600}}).detail,"16% · 169.2K / 1048.6K");
});

test("计时只更新目标运行，保留历史事件和审批", () => {
  const run = { run_id: "a", events: [{ id: "old" }], pending_approval: { request_id: "1" } };
  const other = { run_id: "b", events: [] };
  const next = applyProgress([run, other], ["a", { elapsed: 17 }]);
  assert.equal(next[0].elapsed_secs, 17);
  assert.equal(next[0].events, run.events);
  assert.equal(next[0].pending_approval, run.pending_approval);
  assert.equal(next[1], other);
});

test("事件追加和同 ID 更新保持顺序，不修改原数组", () => {
  const original = [{ run_id: "a", events: [{ id: "1", status: "Running" }] }];
  const added = applyProgress(original, ["a", { event: { id: "2" } }]);
  const updated = applyProgress(added, ["a", { event: { id: "1", status: "Done" } }]);
  assert.deepEqual(updated[0].events, [{ id: "1", status: "Done" }, { id: "2" }]);
  assert.equal(original[0].events.length, 1);
  assert.equal(added[0].events[0].status, "Running");
});

test("迟到的计时和事件不能恢复已完成的运行", () => {
  const runs = [{ run_id: "other", events: [] }];
  assert.equal(applyProgress(runs, ["done", { elapsed: 1 }]), runs);
  assert.equal(applyProgress(runs, ["done", { event: { id: "1" } }]), runs);
});

test("展示人话标题，历史号、原题与同名前缀各自静默匹配", () => {
  const prefix = "一二三四五六七八九十一二三四五六七八九十";
  const sessions = ["T461", "M400-61"].map((id,i)=>({
    id, title: displayTitle(id+" "+prefix+i), search_aliases:[id,id+" "+prefix+i]
  }));
  assert.equal(sessions[0].title, prefix+"0");
  assert.equal(sessions.filter(s=>matchesSession(s,prefix)).length,2);
  assert.deepEqual(sessions.filter(s=>matchesSession(s,"t461 "+prefix)),[sessions[0]]);
  assert.equal(displayTitle("M400-61 · 待补邮件"),"待补邮件");
  assert.equal(displayTitle("T461"),"新对话");
  assert.equal(displayTitle("T461.md 交接"),"T461.md 交接");
});

test("只隐藏系统号壳，保留用户正文和原始文件名", () => {
  const content = "请看 T461 和 T461-report.md";
  for (const sender of ["Me","Gpt"]) assert.equal(messageText({sender,task_id:"T461",content}), content);
  assert.equal(systemText("[10:02] 会话 s-1 本地派发任务 L809 -> GPT","L809"),"[10:02] 本地派发 -> GPT");
  assert.equal(systemText("会话 s-1 本地派发任务 run_123456_1234abef -> GPT","run_123456_1234abef"),"本地派发 -> GPT");
  assert.equal(displayTitle("更正指令 · M123","M123"),"更正指令");
  assert.equal(displayTitle("更正指令 · M123","M124"),"更正指令");
  assert.equal(systemText("[M124] 手机派发 · 会话消息 · M123\n在本会话中回应对任务 M123 的后续消息。","M124"),
    "手机派发 · 会话消息\n在本会话中回应后续消息。");
  assert.equal(systemText("加入已有会话「T461 检查」","M124"),"加入已有会话「检查」");
  assert.equal(systemText("加入已有会话「T461 检查」","T461"),"加入已有会话「检查」");
  assert.equal(messageText({sender:"Muse",task_id:"T461",content:"[T461] 任务 T461 已暂停"}), "任务已暂停");
  assert.equal(systemText("[09:15:10] [T461] 读取 T461-report.md","T461"),"[09:15:10] 读取 T461-report.md");
});

test("已识别的审查只显示结论卡，不修改原始消息和用户示例", () => {
  const review = {verdict:"不通过",reason:"缺失用例"};
  const json = JSON.stringify(review);
  const body = "核对了 T461.md\n示例 " + json;
  const msg = {sender:"Gemini",content:body+"\n"+json,turn_meta:{mode:"Collab",role:"review",review}};
  assert.equal(messageText(msg),"");
  assert.equal(messageText({...msg,sender:"Me"}),msg.content);
  assert.equal(messageText({...msg,turn_meta:undefined}),msg.content);
  assert.equal(messageText({...msg,content:body}),"");
  assert.equal(msg.content,body+"\n"+json);
  assert.equal(systemText("[审查结论文件] 已写入 D:\\a\\run_1234_12ab34cd\\verdict.json（结论：通过）"),
    "[审查结论文件] 已写入 verdict.json（结论：通过）");
});

test("官方摘要与原生正文独立显示，末次增量保留全文和顺序", () => {
  const original = "第一行\n\n" + "完整段落".repeat(6000) + "\n最后一行";
  let runs = [{run_id:"r",events:[]}];
  const push = event => {runs = applyProgress(runs,["r",{event}]);};
  push({id:"a",thought_source:"NativeThought",detail:"第一行",summary_line:"第一行"});
  push({id:"b",thought_source:"OfficialSummary",detail:"摘要",summary_line:"摘要"});
  push({id:"a",thought_source:"NativeThought",detail:original,summary_line:"最后一行"});
  assert.deepEqual(runs[0].events.map(eventLabel),["思考 · 最后一行","官方摘要 · 摘要"]);
  assert.equal(runs[0].events[0].detail,original);
});

test("摘要直接成段，仅相邻命令合组，首段前的命令和尾部提示单列", () => {
  const cmd = id=>({kind:"Command",id,title:"命令"+id,detail:"正文"+id});
  const long = "开头\n"+"内容".repeat(8000)+"末行";
  const first = {id:"a",kind:"Thinking",thought_source:"NativeThought",detail:long,summary_line:"第一段"};
  const second = {id:"b",kind:"Thinking",thought_source:"Commentary",detail:"第二段\n详情"};
  const notice = {kind:"Thinking",thought_source:"UsageNotice",id:"n"};
  const events = Object.freeze([cmd(0),first,cmd(1),cmd(2),second,cmd(3),notice]);
  const groups=thoughtSections(events);
  assert.deepEqual(groups.map(s=>s.commands),[true,false,true,false,true,false]);
  assert.deepEqual(groups.map(s=>s.events.map(e=>e.id)),[[0],["a"],[1,2],["b"],[3],["n"]]);
  assert.equal(groups[1].events[0].detail,long);
  assert.deepEqual(groups.flatMap(s=>s.events),events);
  assert.deepEqual(thoughtSections([]),[]);
});

test("命令组实时摘要随完成收成计数，插件名去重，输出不截断", () => {
  const detail = "$ npm test\nexit code: 0\n"+"OK".repeat(20000);
  const cmd = {kind:"Command",title:"Ran command: npm test",status:"Running",detail};
  const plugin = {kind:"ToolCall",title:"Used mcp__files__read",status:"Done"};
  assert.equal(commandSummary(cmd),"npm test");
  assert.equal(currentCommand([plugin,cmd]),"正在运行 · npm test");
  cmd.status="Done";
  assert.equal(currentCommand([cmd]),undefined);
  assert.equal(commandGroupLabel([cmd]),"执行了 1 条命令");
  assert.equal(commandGroupLabel([plugin,{...plugin,title:"Used files: list"},cmd]),"已使用 files 插件执行了 3 条命令");
  assert.equal(thoughtSections([cmd])[0].events[0].detail,detail);
});

test("先空后满、重连和切换 scope 时按新键同步恢复外层与段落展开态", t => {
  const empty = "timeline:s:run", full = "timeline:s:123:first", segment = full+":0:first";
  const saved = new Map([[full,"1"], [segment,"1"]]);
  const original = Object.getOwnPropertyDescriptor(globalThis,"sessionStorage");
  Object.defineProperty(globalThis,"sessionStorage",{configurable:true,value:{getItem:key=>saved.get(key)}});
  t.after(()=>{ if (original) Object.defineProperty(globalThis,"sessionStorage",original); else delete globalThis.sessionStorage; });
  let state = foldState(empty);
  assert.equal(state.open,false);
  for (const key of [full,empty,full]) {
    state = foldState(key,state);
    assert.equal(state.open,key===full);
  }
  const section = foldState(segment);
  const other = foldState("timeline:other:0:first",section);
  assert.equal(other.open,false);
  assert.equal(foldState(segment,other).open,true);
});

test("模型与旧 ACP 档位先剔除哨兵，再分别使用同成员正式用量和映射值",()=>{
  const meta={mapped:"high",context_usage:{...codex,model:"gpt-6.3-astra"}};
  for (const value of [" 执行端未提供 ","unknown","默认","未提供"]) {
    assert.equal(replyModel({...meta,reported_model:value,reported_effort:value},"Gpt"),"6.3 Astra · high");
  }
  const audit="请求 high · ACP 无法传递档位 · 实际档位 ";
  assert.equal(replyModel({...meta,reported_effort:audit+"执行端未提供"},"Gpt"),"6.3 Astra · high");
  assert.equal(replyModel({...meta,reported_model:"unknown",reported_effort:audit+"medium"},"Gemini"),"medium");
});

test("只在人可读的回复中移除执行端空值声明，模型标签省略空字段",()=>{
  assert.equal(modelLabel("gpt-6.3-astra","high"),"6.3 Astra · high");
  assert.equal(modelLabel("gemini-4-neon","xhigh"),"4 Neon · xhigh");
  assert.equal(modelLabel("gemini-4-neon","请求 max · ACP 下发 xhigh · 实际档位 high"),"4 Neon · high");
  assert.equal(modelLabel("执行端未提供","请求 high · ACP 无法传递档位 · 实际档位 执行端未提供"),"");
  assert.equal(modelLabel(undefined,"执行端未提供"),"");
  assert.equal(cleanReply("答案\n**执行信息**\n- 实际执行模型：gemini-4-neon\n- 实际生效档位：high"),"答案");
  assert.equal(cleanReply("核对完成。本次审查回报模型：Gemini，生效档位：high。结果为 8。"),"核对完成。结果为 8。");
  const history={mapped:"high", model:"request",context_usage:{...codex,model:"gpt-6.3-astra"}};
  assert.equal(replyModel(history,"Gpt"),"6.3 Astra · high");
  assert.equal(replyModel(history,"Gemini"),"high");
  assert.equal(replyModel({...history,context_usage:{...history.context_usage,accuracy:"EstimatedLocal"}},"Gpt"),"high");
  const line="实际执行模型及生效档位均为执行端未提供。";
  assert.equal(cleanReply("结果已保存。"+line),"结果已保存。");
  assert.equal(cleanReply("实际模型：执行端未提供 · 实际档位：执行端未提供\n答复"),"答复");
  assert.equal(messageText({sender:"Me",content:line}),line);
  assert.equal(cleanReply("~~~\n"+line+"\n~~~"),"~~~\n"+line+"\n~~~");
});

test("循环末轮追加与未明确只显示重审和结束，重启待确认不擅自开始",()=>{
  const loop={current_round:3,max_rounds:3,phase:"PausedUnclearVerdict",pending:1};
  const actions=(v)=>loopActions({...loop,...v}).map(([k])=>k);
  assert.deepEqual(actions({}),["resume","end"]);
  assert.deepEqual(actions({current_round:1}),["resume","next","end"]);
  assert.deepEqual(actions({phase:"PausedPendingNextRound",current_round:2}),["next","end"]);
  assert.deepEqual(actions({phase:"Reviewing"}),["pause","redo","end"]);
  assert.deepEqual(actions({phase:"PausedUser"}),["resume","redo","end"]);
  assert.deepEqual(actions({phase:"PausedQuotaWait"}),["end"]);
  assert.deepEqual(actions({queued:true}),[]);
  const review={verdict:"不通过",reason:"补测负值"};
  const m={sender:"Gpt",content:"核对原件\n"+JSON.stringify(review),turn_meta:{mode:"Loop",review}};
  assert.equal(messageText(m),"");
  assert.ok(m.content.endsWith(JSON.stringify(review)));
});
