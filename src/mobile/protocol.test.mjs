import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { acpEffortLabel, batchAction, batchReport, dispatchForDesktop, chatRequest, interruptRequest, receiptRequest } from "./protocol.ts";
import { boundedRefresh, canReplaceTakeover, chooseModel, collaborationSelected, dispatchOpenMeta, editSentMask, interruptedNotice, isConnectionLoss, isReadOnlyWorkspaceCommand, dispatchOptions,
  mergeConnection, mobileCapabilities, nextConnectionLoss, protocolLabel, resolveDispatchedTarget, resolveDispatchSession, resolveRemountScroll, selectSessionBatch, sendWhenIdle, shouldReloadHistory, visibleActions } from "./protocol.ts";

test("启动时原生状态回调丢失可超时重查，迟到的回调不能覆盖新结果",async()=>{
  let finish;
  const stale=boundedRefresh(new Promise(resolve=>{finish=resolve}),5);
  await assert.rejects(stale,/查询超时/);
  const fresh=boundedRefresh(Promise.resolve("online"));
  finish("offline");
  assert.equal(await fresh,"online");
  await assert.rejects(stale,/查询超时/);
});

test("回前台先核对快照，已加载且未变化的对话不重复请求，隐藏的对话不抢连接",()=>{
  const history={id:"a",count:4,edits:1};
  const session={id:"a",message_count:4,message_edits:1};
  assert.equal(shouldReloadHistory(history,"a",session),false);
  assert.equal(shouldReloadHistory(history,undefined,{...session,message_count:5}),false);
  assert.equal(shouldReloadHistory(null,undefined,session),false);
  assert.equal(shouldReloadHistory(null,"a",session),true);
  assert.equal(shouldReloadHistory({...history,error:"offline"},"a",session),true);
});

test("后台中断读取后，消息增删、原位编辑和循环步骤变化都能补读",()=>{
  const history={id:"a",count:4,edits:1};
  const session={id:"a",message_count:4,message_edits:1};
  for(const change of [{message_count:5},{message_count:3},{message_edits:2}]) {
    assert.equal(shouldReloadHistory(history,"a",{...session,...change}),true);
  }
  const loop={...session,active_loop:{target:{revision:"r2"}}};
  assert.equal(shouldReloadHistory(history,"a",loop),true);
  assert.equal(shouldReloadHistory({...history,loopRevision:"r1"},"a",loop),true);
  assert.equal(shouldReloadHistory({...history,loopRevision:"r2"},"a",loop),false);
  assert.equal(shouldReloadHistory({...history,loopRevision:"r2"},"a",session),true);
});

test("回执只移除已发送的正文，保留前插、中间修改、末尾续写及新表情",()=>{
  let text="首条消息", sent=Array.from(text,()=>true);
  for (const [next,expected] of [["首条消息续写","续写"],["前首条消息续写","前续写"],["前首条🐈消息续写","前🐈续写"],
    ["前首条🐕消息续写","前🐕续写"],["前条🐕消息续写","前🐕续写"],["前条🐕息续写","前🐕续写"],["另写一条","另写一条"]]) {
    sent=editSentMask(text,next,sent);
    text=next;
    assert.equal(Array.from(text).filter((_,i)=>!sent[i]).join(""),expected);
  }
});

test("首次忙碌和后续临时断网保留配对，明确撤权才清除",()=>{
  const paired=mergeConnection({state:"busy",paired:false},{state:"busy",paired:true});
  assert.equal(paired.paired,true);
  const offline=mergeConnection(paired,{state:"interrupted",paired:false});
  assert.equal(offline.paired,true);
  const connected={state:"update",paired:true,meta:full};
  for(const state of ["busy","limited","offline"]) {
    assert.equal(mergeConnection(connected,{state,paired:false}),connected);
  }
  assert.deepEqual(mergeConnection(connected,{state:"revoked",paired:false}),{state:"revoked",paired:false});
});

test("后台撤权后的空配对查询保留撤权原因，重新扫码仍能建立连接",()=>{
  const revoked={state:"revoked",paired:false};
  const cleared={state:"unpaired",paired:false};
  assert.equal(mergeConnection(revoked,cleared),revoked);
  assert.equal(mergeConnection({state:"busy",paired:false},cleared),cleared);
  const connected={state:"online",paired:true,meta:full};
  assert.equal(mergeConnection(revoked,connected),connected);
});

test("两种串行顺序共用串行开关，不选中并发",()=>{
  for (const mode of ["Serial","ReverseSerial"]) {
    assert.equal(collaborationSelected(mode,"Serial"),true);
    assert.equal(collaborationSelected(mode,"Parallel"),false);
  }
  assert.equal(collaborationSelected(null,"Serial"),false);
  assert.equal(collaborationSelected("Parallel","Serial"),false);
});

test("旧桌面串行接手只展示一个入口，不隐藏额度暂停及其他操作",()=>{
  const actions=["resume","takeover","message"];
  assert.deepEqual(visibleActions("串行",actions),["takeover","message"]);
  assert.deepEqual(visibleActions("Serial",actions,true),["resume","message"]);
  assert.deepEqual(visibleActions("串行",["pause","takeover"]),["pause","takeover"]);
  assert.deepEqual(visibleActions("并发",actions),actions);
  assert.deepEqual(visibleActions("串行",["resume"]),["resume"]);
});

test("待接手配置失效时仍可改配，不越过桌面授权",()=>{
  const actions=["resume","takeover"];
  assert.equal(canReplaceTakeover("串行",actions,true),true);
  assert.equal(canReplaceTakeover("Serial",actions,true),true);
  assert.equal(canReplaceTakeover("串行",["resume"],true),false);
  assert.equal(canReplaceTakeover("串行",actions,false),false);
  assert.equal(canReplaceTakeover("并发",actions,true),false);
});

test("手输模型只使用同一成员同名模型的档位，空白才使用默认",()=>{
  const models=[{agent:"Gpt",model:"a",preferred:true},{agent:"Gemini",model:"b",preferred:true},
    {agent:"Gpt",model:"c",preferred:false}];
  assert.equal(chooseModel(models,"Gpt"," b "),undefined);
  assert.equal(chooseModel(models,"Gpt","unknown"),undefined);
  assert.equal(chooseModel(models,"Gpt"," c "),models[2]);
  assert.equal(chooseModel(models,"Gpt"," "),models[0]);
});

test("中继短暂中断保留授权，仅首次扫码中断提示重新扫码", () => {
  assert.doesNotMatch(interruptedNotice(false), /扫码|二维码|配对/);
  assert.match(interruptedNotice(true), /重新生成二维码/);
  assert.equal(isConnectionLoss("scan_interrupted"), false);
});

test("pending, limited and application errors do not imply a broken connection", () => {
  for (const state of ["busy", "limited", "missing", "invalid", "revoked", "paired", "disconnected"]) {
    assert.equal(isConnectionLoss(state), false);
  }
  for (const state of ["offline", "interrupted", "desktop_offline", "relay_error", "desktop_contact_timeout"]) {
    assert.equal(isConnectionLoss(state), true);
  }
});

test("only recognized protocol codes can supply a UI label", () => {
  const labels = {running:"运行中"};
  for (const code of ["future", "constructor", "__proto__", "toString"]) {
    assert.equal(protocolLabel(labels, code), undefined);
  }
  assert.equal(protocolLabel(labels, "running"), "运行中");
});

const actions = ["message", "correct", "interrupt", "approval", "takeover", "pause", "resume"];
const full = {
  desktop_version: "2.0.0", instance_id: "desktop",
  protocol_major: 1, protocol_minor: 1,
  permissions: ["view", "tasks", "accounts"],
  features: ["tasks", "task_control", "accounts", "overview", "workspace", "chat_options",
    "grant_tasks", "results", "files", "extended", ...actions],
};

test("普通聊天按工作区协商发送，回执和新命令缺一项就沿用旧命令", () => {
  const payload = {selectedAgent:"Gpt", content:"核对", attachments:[],
    chatOptions:{selections:{Gpt:{model:"chosen",effort:"high"}},reverse:true}};
  for (const extra of [[],["submit_turn"],["turn_receipts"],["submit_turn","turn_receipts"]]) {
    const support = mobileCapabilities({...full, features: [...full.features,...extra]});
    const request = chatRequest(support, null, payload, "key");
    const modern = extra.length === 2;
    assert.equal(request.command, modern ? "submit_turn" : "send_chat_message");
    const body = modern ? request.args.turn : request.args;
    assert.deepEqual(body.chatOptions.selections, payload.chatOptions.selections);
    assert.ok(!("reverse" in body.chatOptions));
    assert.equal(request.args.clientRequestKey, modern ? "key" : undefined);
    const check = receiptRequest(support.submitTurn, "key");
    assert.ok(isReadOnlyWorkspaceCommand(check.command));
    assert.equal(check.command, modern ? "get_turn_receipt" : "get_snapshot");
    assert.equal(isReadOnlyWorkspaceCommand(request.command), false);
  }
  const old = mobileCapabilities({...full,features:full.features.filter(x=>x!=="chat_options")});
  assert.deepEqual(chatRequest(old,null,payload,"k").args, {selectedAgent:"Gpt",content:"核对",attachments:[]});
  const view = mobileCapabilities({...full,permissions:["view"],features:[...full.features,"submit_turn","turn_receipts"]});
  assert.ok(!view.submitTurn && !view.canChat(true,false,false));
});

test("循环草稿切到旧桌面零提交，丢回包重连只查询", () => {
  const calls = [];
  const issue = (request) => calls.push(request.command);
  const old = mobileCapabilities(full);
  assert.throws(()=>issue(chatRequest(old,"Loop",{selectedAgent:"Auto",content:"保留"},"k")),/草稿已保留/);
  assert.equal(calls.length,0);
  const current = mobileCapabilities({...full, features:[...full.features,"submit_turn","turn_receipts"]});
  issue(chatRequest(current,null,{selectedAgent:"Auto",content:"发一次"},"k"));
  issue(receiptRequest(current.submitTurn,"k"));
  issue(receiptRequest(old.submitTurn,"k"));
  assert.deepEqual(calls,["submit_turn","get_turn_receipt","get_snapshot"]);
});

test("v1.1+ uses the handshake even for much older or newer app versions", () => {
  for (const desktop_version of ["0.9.0", "2.2.4", "3.7.12", "future"]) {
    const access = mobileCapabilities({...full, desktop_version, protocol_minor: 4});
    for (const key of ["workspace", "canList", "canView", "canDispatch", "canManage",
      "chatOptions", "grantOnDesktop", "results", "files", "dispatchFields", "uploads"]) assert.equal(access[key], true, key);
    for (const action of actions) assert.equal(access.canAct(action), true, action);
  }
});

test("a v1.1 desktop with no workspace keeps form dispatch, task actions and quota", () => {
  const access = mobileCapabilities({...full, desktop_version: "9.0.0",
    features: ["tasks", "task_control", "overview", "extended", "message", "interrupt", "correct"]});
  for (const key of ["canList", "canView", "canDispatch", "extended"]) assert.equal(access[key], true, key);
  for (const key of ["workspace", "canManage", "chatOptions", "grantOnDesktop", "results", "files", "dispatchFields", "uploads"])
    assert.equal(access[key], false, key);
  assert.deepEqual(actions.filter(access.canAct), ["message", "correct", "interrupt"]);
  assert.equal(access.canChat(true, false, false), false);
});

test("dispatch uploads and chat attachments both require file support on a negotiated workspace", () => {
  const features = ["tasks", "task_control", "workspace", "extended"];
  for (const supported of [false, true]) {
    const access = mobileCapabilities({...full, features: supported ? [...features,"files"] : features});
    assert.equal(access.dispatchFields, true);
    assert.equal(access.uploads, supported);
    assert.equal(access.chatAttachments, supported);
    assert.equal(access.files, supported);
  }
});

test("negotiated task controls require the particular action and ignore future names", () => {
  const features = ["tasks", "task_control", "workspace", "message", "future", "constructor"];
  const access = mobileCapabilities({...full, features});
  assert.deepEqual([...actions, "future", "constructor", "dispatch"].filter(access.canAct), ["message"]);
  assert.equal(access.canChat(true, false, false), true);
  assert.equal(access.canChat(false, false, false), true);
  assert.equal(access.canChat(false, true, false), false);
  assert.equal(access.canChat(false, true, true), true);
  assert.equal(access.chatOptions, false);
  const correction = mobileCapabilities({...full, features: ["tasks", "task_control", "workspace", "correct"]});
  assert.equal(correction.canChat(false, true, false), true);
  assert.equal(correction.canChat(false, false, false), false);
  assert.equal(correction.canChat(false, true, true), false);
});

test("read-only users keep chat drafts, task details, grant guidance and quota without gaining writes", () => {
  const access = mobileCapabilities({...full, permissions: ["view"]});
  for (const key of ["workspace", "canList", "canView", "grantOnDesktop", "results", "files"])
    assert.equal(access[key], true, key);
  for (const key of ["canDispatch", "canManage", "chatOptions", "dispatchFields", "uploads"]) assert.equal(access[key], false, key);
  assert.deepEqual(actions.filter(access.canAct), []);
  assert.equal(access.canChat(true, false, true), false);
  assert.equal(access.canChat(false, true, false), false);
  assert.equal(mobileCapabilities({...full, permissions: ["view"], features: ["accounts"]}).canView, false);
  assert.equal(mobileCapabilities({...full, features: ["accounts"]}).canView, true);
});

test("unknown major, missing view, absent capabilities and disconnected state fail closed", () => {
  for (const meta of [undefined, {...full, protocol_major: 2}, {...full, protocol_minor: -1},
    {...full, permissions: ["tasks", "accounts"]}, {...full, features: ["unknown"]},
    {...full, desktop_version: "9.1.1", features: undefined}]) {
    const access = mobileCapabilities(meta);
    for (const key of ["workspace", "canList", "canView", "canDispatch", "canManage", "grantOnDesktop"])
      assert.equal(access[key], false, key);
    assert.deepEqual(actions.filter(access.canAct), []);
  }
});

test("only legacy v1.0 and unversioned metadata infer missing capabilities from app versions", () => {
  for (const protocol_minor of [undefined, 0]) {
    for (const [desktop_version, overview, workspace, grant] of [
      ["2.0.9", false, false, false], ["2.1.0", true, false, false],
      ["2.2.5", true, true, false], ["2.2.6", true, true, true],
    ]) {
      const access = mobileCapabilities({desktop_version, protocol_minor, instance_id: "legacy",
        permissions: ["view", "tasks"], features: ["tasks", "task_control", "accounts"]});
      assert.equal(access.canView, overview);
      assert.equal(access.extended, overview);
      assert.equal(access.workspace, workspace);
      assert.equal(access.grantOnDesktop, grant);
      assert.equal(access.canDispatch, true);
      assert.equal(access.results, true);
      assert.equal(access.files, overview);
      assert.equal(access.uploads, workspace);
      assert.equal(access.dispatchFields, workspace);
      assert.deepEqual(actions.filter(access.canAct), overview ? actions : ["takeover", "pause", "resume"]);
    }
  }
});

test("strict legacy dispatch payloads omit unsupported fields even if the draft contains them", () => {
  const form = {mode:"Parallel", taskId:"T395", session:"", sessionName:"新对话", checkpoints:"检查", expectedReturn:"结果"};
  const options = (desktop_version, meta={}) => dispatchOptions(mobileCapabilities({
    ...full, desktop_version, protocol_minor:0, ...meta,
  }), form);
  const extras = {mode:"Parallel", task_id:"T395", session_name:"新对话", checkpoints:"检查", expected_return:"结果"};
  assert.deepEqual(options("2.0.0"), {});
  assert.deepEqual(options("2.1.1"), {mode:"Parallel"});
  assert.deepEqual(options("2.2.0"), extras);
  assert.deepEqual(options("2.0.0", {protocol_minor:1}), extras);
  const negotiated = {protocol_minor:1, features:["tasks","task_control","workspace"]};
  assert.deepEqual(options("9.8.7", negotiated), {});
  assert.deepEqual(options("9.8.7", {...negotiated, features:["tasks","task_control","extended"]}), {mode:"Parallel"});
  assert.equal(dispatchOptions(mobileCapabilities(full), {...form, session:"existing"}).session_name, undefined);
});

test("legacy 2.0 desktop can still serve quota through the authorized accounts endpoint", () => {
  const access = mobileCapabilities({...full, protocol_minor:0});
  assert.equal(access.overview, false);
  assert.equal(access.canView, true);
  assert.equal(access.canManage, true);
});

test("反向串行、项目目录和实时用量按当前桌面能力及权限开放", () => {
  const features = [...full.features, "reverse_serial", "project_browser", "sync_usage"];
  const writer = mobileCapabilities({...full, features});
  const viewer = mobileCapabilities({...full, features, permissions:["view"]});
  for (const key of ["reverseSerial", "projectBrowser", "syncUsage"]) {
    assert.equal(writer[key], true);
    assert.equal(mobileCapabilities(full)[key], false);
    assert.equal(viewer[key], key === "syncUsage");
  }
});

test("确认提交撞上 3 秒轮询 busy 时等待通道空闲后继续提交，超时或切后台及时停止", async () => {
  let calls = 0;
  const ok = await sendWhenIdle(async () => {
    calls++;
    return calls < 3 ? { state: "busy" } : { state: "tasks", page: { data: { state: "accepted" } } };
  }, { waitMs: 5, timeoutMs: 200 });
  assert.equal(calls, 3);
  assert.equal(ok.state, "tasks");

  let stoppedCalls = 0;
  let hidden = false;
  const stopped = await sendWhenIdle(async () => {
    stoppedCalls++;
    hidden = true;
    return { state: "busy" };
  }, { waitMs: 5, timeoutMs: 200, stopped: () => hidden });
  assert.equal(stoppedCalls, 1);
  assert.equal(stopped.state, "busy");

  let timedOutCalls = 0;
  const timedOut = await sendWhenIdle(async () => {
    timedOutCalls++;
    return { state: "busy" };
  }, { waitMs: 5, timeoutMs: 25 });
  assert.ok(timedOutCalls >= 2);
  assert.equal(timedOut.state, "busy");

  let expiredCalls = 0;
  const expired = await sendWhenIdle(async () => {
    expiredCalls++;
    return expiredCalls === 1 ? { state: "busy" } : { state: "tasks", page: { data: { state: "accepted" } } };
  }, { waitMs: 40, timeoutMs: 10 });
  assert.equal(expiredCalls, 1);
  assert.equal(expired.state, "busy");
});

test("只读工作区命令识别与连续失联防抖不误伤写操作", () => {
  for (const cmd of ["get_snapshot", "get_session_messages", "get_session_batches", "read_attachment_data_url", "get_model_settings", "browse_projects", "task_logs"]) {
    assert.equal(isReadOnlyWorkspaceCommand(cmd), true, cmd);
  }
  for (const cmd of ["send_chat_message", "dispatch", "delete_session", "respond_approval", "takeover_paused_task"]) {
    assert.equal(isReadOnlyWorkspaceCommand(cmd), false, cmd);
  }
  const first = nextConnectionLoss(0, true);
  assert.deepEqual(first, { streak: 1, offline: false });
  const second = nextConnectionLoss(first.streak, true);
  assert.deepEqual(second, { streak: 2, offline: true });
  assert.deepEqual(nextConnectionLoss(second.streak, false), { streak: 0, offline: false });
});

test("新建派发按回执会话或批次精确查询，去掉标题猜测并覆盖排队、相似编号、回执补查和首次刷新失败", async () => {
  const batchId = "a".repeat(64);
  const queuedSnap = {
    sessions: [
      { id: "s-old", title: "复查 M0120" },
      { id: "s-new", title: "检查手机界面" },
    ],
    live_runs: [],
    tasks: [],
  };

  // 去掉标题包含猜测：仅凭任务号 M012 且任务处于 Pending 排队时，绝不误选“复查 M0120”
  assert.equal(resolveDispatchSession({ task: "M012" }, queuedSnap), undefined);
  // 相似编号精确匹配：M0120 在运行中也不匹配 M012
  assert.equal(
    resolveDispatchSession(
      { task: "M012" },
      { ...queuedSnap, live_runs: [{ task_id: "M0120", session_id: "s-old" }] },
    ),
    undefined,
  );
  // 派发回执携带实际会话 ID 时，排队中也能直接选中新会话
  assert.equal(resolveDispatchSession({ id: batchId, sessionId: "s-new", task: "M012" }, queuedSnap), "s-new");

  // 回执补查（submitted=false）优先使用回执 session，绝不误用表单当前选中的其他会话
  assert.deepEqual(
    dispatchOpenMeta({ id: batchId, task: "M012", session: "s-new" }, "s-old", false),
    { sessionId: "s-new", task: "M012" },
  );
  assert.deepEqual(
    dispatchOpenMeta({ id: batchId, task: "M012" }, "s-old", false),
    { sessionId: undefined, task: "M012" },
  );
  assert.deepEqual(
    dispatchOpenMeta({ id: batchId, task: "M012" }, "s-old", true),
    { sessionId: "s-old", task: "M012" },
  );

  // 回执缺少 sessionId 时通过批次 ID 精确查询，且不会误选相似编号旧会话
  let queriedBatch = "";
  const viaBatch = await resolveDispatchedTarget({
    target: { id: batchId, task: "M012" },
    cachedSnapshot: { sessions: [{ id: "s-old", title: "复查 M0120" }], live_runs: [], tasks: [] },
    refreshSnapshot: async () => queuedSnap,
    lookupBatchSession: async (id) => {
      queriedBatch = id;
      return "s-new";
    },
  });
  assert.equal(queriedBatch, batchId);
  assert.deepEqual(viaBatch.outcome, { kind: "open", sessionId: "s-new" });

  // 首次刷新失败时缓存尚无新会话，保留跳转目标等待重试，不清空也不跳错
  const staleSnap = { sessions: [{ id: "s-old", title: "复查 M0120" }], live_runs: [], tasks: [] };
  const firstFail = await resolveDispatchedTarget({
    target: { id: batchId, sessionId: "s-new", task: "M012" },
    cachedSnapshot: staleSnap,
    refreshSnapshot: async () => { throw new Error("network timeout"); },
    lookupBatchSession: async () => "s-new",
  });
  assert.deepEqual(firstFail.outcome, { kind: "retry" });
  assert.equal(firstFail.refreshed, false);

  // 后续刷新成功拿到含新会话的快照后，立即打开精确目标会话
  const secondOk = await resolveDispatchedTarget({
    target: { id: batchId, sessionId: "s-new", task: "M012" },
    cachedSnapshot: staleSnap,
    refreshSnapshot: async () => queuedSnap,
    lookupBatchSession: async () => "s-new",
  });
  assert.deepEqual(secondOk.outcome, { kind: "open", sessionId: "s-new" });
  assert.equal(secondOk.refreshed, true);
});

test("桌面与手机各自挂载一次，共享模块不导入页面入口", () => {
  for (const dir of [new URL("../", import.meta.url), new URL("./", import.meta.url)]) {
    for (const file of readdirSync(dir).filter(name => /\.tsx?$/.test(name))) {
      const source = readFileSync(new URL(file, dir), "utf8");
      assert.doesNotMatch(source, /from\s*["'](?:\.\.?\/)+(?:mobile\/)?main(?:\.tsx)?["']/, file);
      assert.equal(source.match(/\bcreateRoot\s*\(/g)?.length ?? 0, file === "main.tsx" ? 1 : 0, file);
    }
  }
});

test("同号运行或暂停任务不能替代回执，换桌面或回执范围后不再跳转", async () => {
  const id = "a".repeat(64);
  const desktop = JSON.stringify(["pc1","scope1"]);
  const target = { desktop, seq: 1, id, task: "M012", sessionId: "s-new" };
  assert.equal(dispatchForDesktop(target, desktop), target);
  assert.equal(dispatchForDesktop(target, JSON.stringify(["pc2","scope1"])), undefined);
  assert.equal(dispatchForDesktop(target, JSON.stringify(["pc1","scope2"])), undefined);
  const old = { task_id: "M012", session_id: "s-old" };
  for (const running of [true, false]) {
    const stale = {
      sessions: [{ id: "s-old", title: "旧会话" }],
      live_runs: running ? [old] : [],
      tasks: running ? [] : [{ ...old, target: { batch: "b".repeat(64) } }],
    };
    assert.equal(resolveDispatchSession({ task: "M012" }, stale), "s-old");
    assert.equal(resolveDispatchSession(target, stale, "s-old"), undefined);
    assert.equal(resolveDispatchSession({ id, task: "M012" }, stale), undefined);
    let calls = 0;
    const retry = await resolveDispatchedTarget({
      target, cachedSnapshot: stale,
      refreshSnapshot: async () => { throw Error("offline"); },
      lookupBatchSession: async batch => { calls++; assert.equal(batch, id); return "s-new"; },
    });
    assert.equal(calls, 1);
    assert.equal(retry.outcome.kind, "retry");
    const fresh = { ...stale, sessions: [...stale.sessions, { id: "s-new", title: "新会话" }] };
    assert.equal(resolveDispatchSession(target, fresh), "s-new");
    assert.equal(resolveDispatchSession({ id, task: "M012" }, fresh, "s-new"), "s-new");
    assert.equal(resolveDispatchSession({ id }, { ...stale, tasks: [{ ...old, target: { batch: id } }] }), "s-old");
  }
});

test("只读用户按选中批次查看报告，按协商能力显示文件入口", () => {
  const viewer = mobileCapabilities({ ...full, permissions: ["view"] });
  const items = ["first", "second"].map(id => ({ id, batch: "batch-" + id, session_id: "s" }));
  const { selected } = selectSessionBatch(items, "s", "second", viewer.canAct);
  assert.deepEqual(batchReport(selected, viewer), {
    id: "second", batch: "batch-second", label: "查看报告与返回文件",
  });
  assert.equal(batchReport(selected, { ...viewer, files: false }).label, "查看报告");
  assert.equal(batchReport(selected, { ...viewer, results: false }), undefined);
  assert.equal(batchReport({ id: "legacy" }, viewer), undefined);
});

test("ACP 下发档位与执行端回报分别显示，不能下发或没有回报时明确说明", () => {
  assert.equal(acpEffortLabel({sent:"xhigh", reported:"high"}), "ACP 下发 xhigh · 实际档位 high");
  assert.equal(acpEffortLabel({sent:"xhigh", reported:null}), "ACP 下发 xhigh · 实际档位 执行端未提供");
  assert.equal(acpEffortLabel({sent:null, reported:null}), "ACP 无法传递档位 · 实际档位 执行端未提供");
});

test("对话内批次按会话隔离并保留排队暂停与批次日志入口", () => {
  const mk = (id, task, session_id, status, actions) => ({
    id,
    task,
    session: "会话",
    session_id,
    project: "项目",
    source: "手机",
    status,
    at: 1000,
    note: "等待会话空闲",
    batch: id,
    runs: [],
    actions,
    revision: "r-" + task,
    expected: 1,
  });
  const list = [
    mk("b".repeat(64), "M012", "s1", "queued", ["pause", "message"]),
    mk("c".repeat(64), "M013", "s1", "queued", ["pause", "message"]),
    mk("d".repeat(64), "M014", "s2", "queued", ["pause", "message"]),
  ];
  const fullAccess = mobileCapabilities(full);
  const selectedFirst = selectSessionBatch(list, "s1", "b".repeat(64), fullAccess.canAct);
  assert.deepEqual(selectedFirst.batches.map((b) => b.task), ["M012", "M013"]);
  assert.equal(selectedFirst.selected?.task, "M012");
  assert.deepEqual(selectedFirst.selected?.actions, ["pause", "message"]);
  assert.equal(selectedFirst.selected?.batch, "b".repeat(64));

  const selectedSecond = selectSessionBatch(list, "s1", "c".repeat(64), fullAccess.canAct);
  assert.equal(selectedSecond.selected?.task, "M013");

  // 只读权限隐藏写操作，但仍保留批次列表和 batch ID 供查看日志
  const readOnly = mobileCapabilities({ ...full, permissions: ["view"] });
  const viewer = selectSessionBatch(list, "s1", "b".repeat(64), readOnly.canAct);
  assert.equal(viewer.batches.length, 2);
  assert.deepEqual(viewer.selected?.actions, []);
  assert.equal(viewer.selected?.batch, "b".repeat(64));
});

test("网络恢复或重开同一对话在消息数不变时重试失败的历史请求，重挂载恢复阅读位置或定位最新", () => {
  // 历史读取失败后（消息数与编辑数未变），仍判定需要重读
  assert.equal(shouldReloadHistory({ id: "s1", error: "读取会话失败：offline" }, "s1"), true);
  // 尚未加载或切换了会话，需要加载
  assert.equal(shouldReloadHistory(null, "s1"), true);
  assert.equal(shouldReloadHistory({ id: "s2" }, "s1"), true);
  // 已成功加载当前会话且无错误，无需重复读取
  assert.equal(shouldReloadHistory({ id: "s1" }, "s1"), false);
  assert.equal(shouldReloadHistory(null, undefined), false);

  // 消息区重新挂载时：曾停留在阅读历史位置 -> 精确恢复阅读位置
  assert.deepEqual(
    resolveRemountScroll({ top: 420, readingHistory: true }, { scrollHeight: 2400, clientHeight: 600 }),
    { top: 420, readingHistory: true, toBottom: false },
  );
  // 阅读位置超出内容高度时钳位到最大可滚位置，靠近底部时取消历史态
  assert.deepEqual(
    resolveRemountScroll({ top: 5000, readingHistory: true }, { scrollHeight: 1200, clientHeight: 600 }),
    { top: 600, readingHistory: false, toBottom: false },
  );
  // 曾停留在最新底部或无保存位置 -> 定位最新消息（绝不停在顶部 0）
  assert.deepEqual(
    resolveRemountScroll({ top: 1800, readingHistory: false }, { scrollHeight: 2400, clientHeight: 600 }),
    { top: 1800, readingHistory: false, toBottom: true },
  );
  assert.deepEqual(
    resolveRemountScroll(undefined, { scrollHeight: 2400, clientHeight: 600 }),
    { top: 1800, readingHistory: false, toBottom: true },
  );
});

test("运行中立即暂停单独协商，旧版暂停和聊天回执不代表可打断当前步", () => {
  const old = {...full, features:[...full.features,"submit_turn","turn_receipts"]};
  assert.equal(mobileCapabilities(old).canAct("pause"), true);
  assert.equal(mobileCapabilities(old).livePause, false);
  const current = {...old, features:[...old.features,"live_pause"]};
  assert.equal(mobileCapabilities(current).livePause, true);
  assert.equal(mobileCapabilities({...current, permissions:["view"]}).livePause, false);
  assert.equal(mobileCapabilities({...current, features:current.features.filter(f=>f!=="pause")}).livePause, false);
});

test("双端仅在路由期间按路由标识打断，真实运行步骤不可退回整会话打断", () => {
  const session = {id:"s", running_count:1, route_key:"route-a"};
  const request = interruptRequest(session, undefined, []);
  session.route_key = "route-b";
  assert.deepEqual(request,{sessionId:"s",routeKey:"route-a"});
  assert.throws(() => interruptRequest({id:"s",running_count:1}, undefined, []), /刷新对话/);
  const run = {task_id:"t",step_index:2};
  assert.throws(() => interruptRequest(session, run, []), /刷新对话/);
  const target = {id:"batch", revision:"v2", expected:2, live_key:"remaining"};
  assert.deepEqual(interruptRequest(session, {...run,target}, []), {sessionId:"s",target});
  const old = {...target,status:"running",task:"t",runs:[{number:2}],actions:["interrupt"]};
  assert.deepEqual(interruptRequest(session,run,[old]), {sessionId:"s",target});
  assert.throws(() => interruptRequest(session,run,[{...old,task:"other"}]), /刷新对话/);
});

test("对话停止、运行中暂停、排队暂停和接手都发送同一批次与步骤", () => {
  const target = {id:"b1", revision:"v2", expected:3, live_key:"run-set"};
  const selection = {agent:"Gpt", model:"model", effort:"high", extra:"继续"};
  for (const [action, operation, extra] of [
    ["interrupt", "interrupt", {kind:"run-set"}],
    ["pauseLive", "pause", {kind:"running", live_key:"run-set"}],
    ["pause", "pause", {kind:"queued"}],
    ["takeover", "takeover", selection],
    ["resume", "resume", {}],
  ]) {
    const req = batchAction(target, action, selection);
    assert.deepEqual([req.id, req.revision, req.operation], ["b1","v2", operation]);
    assert.deepEqual(JSON.parse(req.payload), {batch:"b1", expected:3, ...extra});
    for (const field of ["id", "revision", "expected"]) {
      assert.throws(() => batchAction({...target, [field]:undefined}, action, selection), /刷新对话/);
    }
  }
  for (const action of ["interrupt","pauseLive"]) {
    assert.throws(() => batchAction({...target,live_key:""}, action), /缺少当前运行步骤/);
  }
  assert.throws(() => batchAction(target, "takeover"), /请选择接手成员/);
});

test("自定义步骤独立协商，单成员一到多步保留每次选的模型与档位", () => {
  const choices = [{agent:"Gpt",model:"model-a",effort:"high"}, {agent:"Gpt",model:"model-b",effort:"medium"},
    {agent:"Gpt",model:"model-a",effort:"max"}];
  for (const reverse of [false,true]) for (const receipt of [false,true]) {
    const features = [...full.features, ...(reverse ? ["reverse_serial"] : []),
      ...(receipt ? ["submit_turn","turn_receipts"] : [])];
    const current = mobileCapabilities({...full,features:[...features,"custom_steps"]});
    const old = mobileCapabilities({...full,features});
    assert.equal(current.customSteps,true);
    assert.equal(old.customSteps,false);
    assert.equal(mobileCapabilities({...full,features:[...features,"custom_steps"],permissions:["view"]}).customSteps,false);
    for (const count of [1,2,3]) {
      const payload = {selectedAgent:"All",newSessionAllowedAgents:["Gpt"],content:"审查页面",attachments:[{file_name:"图.png"}],
        chatOptions:{mode:"Custom",selections:{},custom_steps:choices.slice(0,count)}};
      const before = structuredClone(payload);
      const request = chatRequest(current,"Custom",payload,"once");
      assert.equal(request.command,receipt ? "submit_turn" : "send_chat_message");
      assert.deepEqual(receipt ? request.args.turn : request.args,before);
      assert.throws(()=>chatRequest(old,"Custom",payload,"once"),/草稿已保留/);
      assert.throws(()=>chatRequest(old,"Custom",{selectedAgent:"Auto"},"once"),/草稿已保留/);
      assert.deepEqual(payload,before);
    }
  }
});

test("旧手机正反序都用 All 和 Serial，旧桌面无工作区不降级提交新模式", () => {
  const old = mobileCapabilities({...full,features:[...full.features,"reverse_serial"]});
  for (const reverse of [false,true]) {
    const payload = {selectedAgent:"All",content:"按原顺序",chatOptions:{mode:"Serial",selections:{},...(reverse && {reverse})}};
    assert.deepEqual(chatRequest(old,reverse?"ReverseSerial":"Serial",payload,"k").args,payload);
  }
  const form = mobileCapabilities({...full,permissions:["view","tasks"],features:["tasks","task_control","extended"]});
  assert.ok(form.canDispatch && form.extended && !form.composer && !form.workspace && !form.uploads);
  for (const mode of ["Custom","Collab","Loop"]) {
    const payload = {selectedAgent:"All",content:"保留",attachments:[{file_name:"图.png"}]};
    assert.throws(()=>chatRequest(form,mode,payload,"once"),/草稿已保留/);
  }
});

test("同一成员的执行和审查独立发送，旧工作区不把协作当成全员并发", () => {
  const roles={execute:{agent:"Gpt",model:"first",effort:"high"},review:{agent:"Gpt",model:"second",effort:"max"}};
  const payload={content:"目标",selectedAgent:"All",chatOptions:{mode:"Collab",roles,selections:{}}};
  const support=mobileCapabilities({...full,features:[...full.features,"submit_turn","turn_receipts","collab"]});
  const request=chatRequest(support,"Collab",payload,"pair");
  assert.deepEqual(request.args.turn.chatOptions.roles,roles);
  assert.equal(request.command,"submit_turn");
  assert.throws(()=>chatRequest(mobileCapabilities(full),"Collab",payload,"pair"),/草稿已保留/);
  assert.equal(mobileCapabilities({...full,permissions:["view"]}).collab,false);
});

test("两支并行运行各自发送暂停和停止，保留每支的版本和运行标识",()=>{
  for (const [id,step] of [["first",1],["second",2]]) {
    const target={id,revision:id+"-rev",expected:step,live_key:id+"-run"};
    const stop=batchAction(target,"interrupt");
    const pause=batchAction(target,"pauseLive");
    assert.equal(stop.id,id);
    assert.equal(stop.revision,target.revision);
    assert.equal(JSON.parse(stop.payload).kind,target.live_key);
    assert.deepEqual(JSON.parse(pause.payload),{batch:id,expected:step,kind:"running",live_key:target.live_key});
  }
});

test("循环用同一对话请求发送两套模型和轮数，旧连接切换后不提交",()=>{
  const features=[...full.features,"submit_turn","turn_receipts","loop_mode"];
  const current=mobileCapabilities({...full,features});
  const roles={execute:{agent:"Gpt",model:"one",effort:"high"},review:{agent:"Gpt",model:"two",effort:"max"}};
  for (const max_rounds of [3,4,5]) {
    const payload={content:"目标",selectedAgent:"All",chatOptions:{mode:"Loop",roles,selections:{},max_rounds}};
    const req=chatRequest(current,"Loop",payload,"once");
    assert.deepEqual(req,{command:"submit_turn",args:{clientRequestKey:"once",turn:payload}});
    for (const name of ["loop_mode","turn_receipts","submit_turn","chat_options"]) {
      const old=mobileCapabilities({...full,features:features.filter(v=>v!==name)});
      assert.equal(old.loopMode,false);
      assert.throws(()=>chatRequest(old,"Loop",payload,"once"),/草稿已保留/);
    }
  }
});
