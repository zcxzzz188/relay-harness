import assert from "node:assert/strict";
import test from "node:test";
import { buildEditableSelections, changedModelSelections, settingsEfforts } from "./modelSettings.ts";

const model = "gemini-4-neon";
const levels = ["low", "medium", "high", "xhigh", "max"];
const stored = {
  Gemini: { model, effort: "low", available_efforts: levels },
  GPT: { model: "gpt-6.3-astra", effort: "high", available_efforts: ["medium", "high"] },
};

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
