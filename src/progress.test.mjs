import test from "node:test";
import assert from "node:assert/strict";
import { loopActions, applyProgress, displayTitle, matchesSession, messageText, eventLabel, systemText } from "./progress.ts";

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

test("只折合审查卡已展示的末行结论，保留正文、示例和原始消息", () => {
  const review = {verdict:"不通过",reason:"缺失用例"};
  const json = JSON.stringify(review);
  const body = "核对了 T461.md\n示例 " + json;
  const msg = {sender:"Gemini",content:body+"\n"+json,turn_meta:{mode:"Collab",role:"review",review}};
  assert.equal(messageText(msg),body);
  assert.equal(messageText({...msg,sender:"Me"}),msg.content);
  assert.equal(messageText({...msg,turn_meta:undefined}),msg.content);
  assert.equal(messageText({...msg,content:body}),body);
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
  assert.equal(messageText(m),"核对原件");
  assert.ok(m.content.endsWith(JSON.stringify(review)));
});
