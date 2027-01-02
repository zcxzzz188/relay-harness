import assert from "node:assert/strict";
import test from "node:test";
import {
  effortLabel, friendlyModel, modelRows,
  buildEditableSelections,
  changedModelSelections,
  saveModelDraft,
  pickTakeoverDefaultEffort,
  settingsEfforts,
  takeoverLiveEfforts,
  takeoverLiveModels,
  takeoverOtherAgentsNotice,
  takeoverQueryNotice,
} from "./modelSettings.ts";

test("双端选择器合并默认模型，保留原始模型名与档位顺序", () => {
  const models = ["gpt-6.3-astra","gpt-6.2-sol","gpt-6.1-terra","gpt-6-luna","gpt-5.5"];
  const rows = modelRows([...models," gpt-6.3-astra "], models[0], models[0]);
  assert.deepEqual(rows.current.map(friendlyModel), ["6.3 Astra","6.2 Sol","6.1 Terra","6 Luna"]);
  assert.deepEqual(rows.legacy, ["gpt-5.5"]);
  assert.equal(friendlyModel("gemini-4-neon"), "4 Neon");
  assert.deepEqual(modelRows(["gemini-4-neon","gemini-3.8-flash"], "gemini-4-neon").legacy, ["gemini-3.8-flash"]);
  assert.equal(effortLabel("xhigh"), "极高");
  assert.equal(effortLabel("high"), "高");
});

const model = "gemini-4-neon";
const levels = ["low", "medium", "high", "xhigh", "max"];
const stored = {
  Gemini: { model, effort: "low", available_efforts: levels },
  GPT: { model: "gpt-6.3-astra", effort: "high", available_efforts: ["medium", "high"] },
};

test("保存未返回时编辑 Watchdog 和模型，保留新草稿并用新版本再次保存", async () => {
  const capabilities = [{ name: "GPT", models: [stored.GPT.model], efforts: ["medium", "high"] }];
  let revision = "r0", base = buildEditableSelections(capabilities, stored);
  let draft = structuredClone(base), watchdog = true, saved = false;
  const edited = { current: Symbol() };
  draft.GPT.effort = "medium";
  const updateBase = (rev, selections) => { revision = rev; base = selections; };
  const accept = ({payload}) => {
    updateBase(payload.revision, buildEditableSelections(capabilities, payload.selections));
    draft = structuredClone(base);
    watchdog = payload.watchdog_enabled;
    saved = true;
  };
  const first = Promise.withResolvers();
  const submitted = changedModelSelections(capabilities, base, draft);
  const pending = saveModelDraft(edited, () => first.promise, updateBase, accept);
  watchdog = false;
  // Reverting to r0 is still a change against the first response.
  draft.GPT.effort = "high";
  const newer = edited.current = Symbol();
  first.resolve({payload: {revision: "r1", capabilities, selections: submitted, watchdog_enabled: true}});
  await pending;
  assert.equal(edited.current, newer);
  assert.equal(saved, false);
  assert.equal(watchdog, false);
  assert.equal(draft.GPT.effort, "high");
  await saveModelDraft(edited, async () => {
    assert.equal(revision, "r1");
    const selections = changedModelSelections(capabilities, base, draft);
    assert.deepEqual(selections, {GPT: stored.GPT});
    return {payload: {revision: "r2", capabilities, selections, watchdog_enabled: watchdog}};
  }, updateBase, accept);
  assert.equal(edited.current, null);
  assert.equal(saved, true);
  assert.equal(revision, "r2");
  assert.equal(watchdog, false);
  assert.deepEqual(changedModelSelections(capabilities, base, draft), {});
});

for (const specific of [false, true]) {
  test(`Gemini 使用${specific ? "逐模型" : "通用"}档位时，桌面只改 GPT 或路由不会提交 Gemini`, () => {
    const caps = [
      { name: "Gemini", models: [model], efforts: levels, model_efforts: specific ? { [model]: levels } : {} },
      { name: "GPT", models: [stored.GPT.model], model_efforts: { [stored.GPT.model]: ["medium", "high"] } },
    ];
    const initial = buildEditableSelections(caps, stored);
    assert.deepEqual(initial.Gemini, stored.Gemini);
    assert.deepEqual(changedModelSelections(caps, initial, structuredClone(initial)), {});
    const draft = structuredClone(initial);
    draft.GPT.effort = "medium";
    assert.deepEqual(changedModelSelections(caps, initial, draft), { GPT: { ...stored.GPT, effort: "medium" } });
    draft.GPT.effort = "high";
    draft.Gemini.effort = "medium";
    assert.deepEqual(changedModelSelections(caps, initial, draft), { Gemini: { ...stored.Gemini, effort: "medium" } });
  });
}

test("逐模型表不完整时不借用通用档位，不提交推算值", () => {
  const cap = { name: "Gemini", models: [model], efforts: levels, model_efforts: { other: levels } };
  assert.deepEqual(settingsEfforts(cap, model), []);
  const initial = buildEditableSelections([cap], stored);
  assert.equal(initial.Gemini.effort, "low");
  assert.deepEqual(changedModelSelections([cap], initial, structuredClone(initial)), {});
});

test("接手模型辅助函数仅展示实时查询结果，查不到时给出明确提示", () => {
  const liveGpt = {
    agent: "Gpt",
    name: "GPT",
    models: ["gpt-6.3-astra", "gpt-6-luna"],
    efforts: ["low", "medium", "high", "xhigh", "max", "ultra"],
    model_efforts: {
      "gpt-6.3-astra": ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
      "gpt-6-luna": ["low", "medium", "high", "xhigh", "max"],
    },
    model_default_efforts: { "gpt-6.3-astra": "low" },
    queried_live: true,
    note: null,
  };
  const failedGemini = {
    agent: "Gemini",
    name: "Gemini",
    models: ["gemini-4-neon"],
    efforts: ["low", "medium", "high"],
    model_efforts: {},
    queried_live: false,
    note: "未能查询到（Gemini：未登录或登录已失效），显示默认值",
  };

  assert.deepEqual(takeoverLiveModels(liveGpt), ["gpt-6.3-astra", "gpt-6-luna"]);
  assert.deepEqual(takeoverLiveEfforts(liveGpt, "gpt-6.3-astra"), [
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
  ]);
  assert.equal(pickTakeoverDefaultEffort(liveGpt, "gpt-6.3-astra"), "low");
  assert.equal(pickTakeoverDefaultEffort(liveGpt, "gpt-6-luna"), "medium");

  // Unqueried fallback capabilities must not masquerade as live dropdown options.
  assert.deepEqual(takeoverLiveModels(failedGemini), []);
  assert.deepEqual(takeoverLiveEfforts(failedGemini, "gemini-4-neon"), []);

  assert.equal(takeoverQueryNotice("GPT", liveGpt, "ready", null), null);
  assert.match(takeoverQueryNotice("GPT", liveGpt, "loading", null)?.text ?? "", /正在实时查询/);
  assert.match(takeoverQueryNotice("GPT", liveGpt, "error", "网络超时")?.text ?? "", /网络超时/);
  assert.match(
    takeoverQueryNotice("Gemini", failedGemini, "ready", null)?.text ?? "",
    /未能实时查询到 Gemini 可用模型.*未登录/,
  );
  assert.match(
    takeoverOtherAgentsNotice(["Gpt", "Gemini"], "Gpt", [liveGpt, failedGemini], "ready") ?? "",
    /Gemini 暂未实时查到可用模型/,
  );
  assert.equal(
    takeoverOtherAgentsNotice(["Gpt", "Gemini"], "Gemini", [liveGpt, failedGemini], "ready"),
    null,
  );
  // Stale or unknown model yields empty efforts without borrowing another model's levels.
  assert.deepEqual(takeoverLiveEfforts(liveGpt, "gpt-old-removed"), []);
  assert.equal(pickTakeoverDefaultEffort(liveGpt, "gpt-old-removed"), "");
  assert.equal(takeoverOtherAgentsNotice(["Gpt", "Gemini"], "Gpt", [liveGpt, failedGemini], "loading"), null);
});

test("协作默认值按角色读回，只改审查档位保留执行配置",()=>{
  const caps=[{agent:"Gpt",name:"GPT",models:["one","two"],efforts:["high","max"]}];
  const roles={execute:{model:"one",effort:"high"},review:{model:"two",effort:"max"}};
  const before=buildEditableSelections(caps,{GPT:{model:"one",effort:"high",role_defaults:roles}});
  assert.deepEqual(before.GPT.role_defaults,roles);
  const after=structuredClone(before);
  after.GPT.role_defaults.review.effort="high";
  const changes=changedModelSelections(caps,before,after);
  assert.deepEqual(changes.GPT.role_defaults.execute,roles.execute);
  assert.equal(changes.GPT.role_defaults.review.model,"two");
  assert.equal(changes.GPT.role_defaults.review.effort,"high");
  assert.deepEqual(changedModelSelections(caps,before,structuredClone(before)),{});
});
