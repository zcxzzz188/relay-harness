import { test } from "node:test";
import assert from "node:assert/strict";
import { boundedRefresh, canReplaceTakeover, chooseModel, collaborationSelected, editSentMask, interruptedNotice, isConnectionLoss, dispatchOptions,
  mergeConnection, mobileCapabilities, protocolLabel, visibleActions } from "./protocol.ts";

test("启动时原生状态回调丢失可超时重查，迟到的回调不能覆盖新结果",async()=>{
  let finish;
  const stale=boundedRefresh(new Promise(resolve=>{finish=resolve}),5);
  await assert.rejects(stale,/查询超时/);
  const fresh=boundedRefresh(Promise.resolve("online"));
  finish("offline");
  assert.equal(await fresh,"online");
  await assert.rejects(stale,/查询超时/);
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
