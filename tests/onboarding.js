// Run with node --test tests/onboarding.js. No Mac permissions are requested.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");

async function setup() {
  const source = fs.readFileSync(__dirname + "/../app/ui/onboarding.js", "utf8");
  const elements = new Map();
  const calls = [];
  let tick;
  function get(id) {
    if (!elements.has(id)) elements.set(id, {
      textContent: "", addEventListener() {}, getBoundingClientRect:()=>({x:12,y:12,width:64,height:64}), setAttribute() {}, classList: { toggle() {} },
      insertAdjacentHTML() {},
    });
    return elements.get(id);
  }
  const values = {
    get_onboarding_status: { microphone: "not_determined", speech: "denied",
      screen_recording: true, accessibility: false, input_monitoring: false },
    check_claude: "missing",
  };
  const window = {
    __TAURI__: { window: { getCurrentWindow: () => ({ isVisible: async () => true }) } },
    addEventListener() {},
    Seadive: {
      initTheme() {}, listen() {},
      async invoke(name, args) { calls.push([name, args]); return values[name]; },
    },
  };
  vm.runInNewContext(source, { window, ResizeObserver:class {observe(){}}, document: { getElementById: get },
    clearInterval() {}, setInterval(fn) { tick = fn; } });
  await new Promise(resolve => setImmediate(resolve));
  return { get, calls, values, poll: () => tick() };
}

test("requested and denied voice permissions take different paths", async () => {
  const { get, calls } = await setup();
  assert.equal(get("microphone").textContent, "Allow");
  await get("microphone").onclick();
  assert.equal(calls.find(([name]) => name === "request_permission")[1].kind, "microphone");
  await get("speech").onclick();
  assert.equal(calls.at(-1)[1].pane, "speech_recognition");
});

test("app drag and Finder use native commands without accepting paths", async () => {
  const { get, calls, poll } = await setup();
  await get("accessibility").onclick();
  assert.equal(calls.filter(([name]) => name === "setup_panel").at(-1)[1].compact, true);
  assert.equal(calls.at(-1)[1].pane, "accessibility");
  assert.equal(calls.find(([name])=>name==="position_drag_icon")[1].rect.length,4);
  await get("finder").onclick();
  assert.deepEqual(calls.at(-1), ["reveal_seadive", undefined]);
  await poll();
  await get("back").onclick();
  assert.equal(calls.filter(([name]) => name === "setup_panel").at(-1)[1].compact, false);
  assert.equal(calls.filter(([name]) => name === "check_claude").length, 1);
});

test("CLI sign-in and optional monitoring do not mask incomplete setup", async () => {
  const { get, values, calls } = await setup();
  assert.equal(get("claude_sign_in-status").textContent, "Missing");
  await get("claude_sign_in").onclick();
  assert.equal(calls.at(-1)[0], "installation_guide");
  values.check_claude = "signed_out";
  await get("refresh").onclick();
  assert.equal(get("claude_sign_in-status").textContent, "Signed out");
  values.check_claude = "claude_account";
  Object.assign(values.get_onboarding_status, {accessibility:true, microphone:"granted", speech:"granted"});
  await get("refresh").onclick();
  assert.equal(get("progress").textContent, "5 of 5 ready");
  assert.equal(get("input_monitoring-status").textContent, "Off");
  await get("finish").onclick();
  assert.equal(calls.at(-1)[0], "complete_onboarding");
});
