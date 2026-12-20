(() => {
  const { invoke, listen, initTheme } = window.Seadive;
  const el = id => document.getElementById(id);
  const rows = [
    ["accessibility", "Accessibility", "Click, type and move controls on your behalf.", "M12 2a2 2 0 1 0 0 4 2 2 0 1 0 0-4 M3 8l9 1 9-1 M12 9v5m-5 8 5-8 5 8"],
    ["screen_recording", "Screen Recording", "Share screen images with Claude for desktop tasks.", "M3 4h18v13H3z M8 21h8 M12 17v4"],
    ["microphone", "Microphone", "Hear your commands while listening is on.", "M9 5a3 3 0 0 1 6 0v6a3 3 0 0 1-6 0z M5 10v1a7 7 0 0 0 14 0v-1 M12 18v4 M9 22h6"],
    ["speech", "Speech Recognition", "Turn voice into text on this Mac.", "M3 10v4 M7 6v12 M12 2v20 M17 7v10 M21 10v4"],
    ["input_monitoring", "Input Monitoring · optional", "Press Esc twice to stop from any app.", "M2 5h20v14H2z M6 9h.2 M10 9h.2 M14 9h.2 M18 9h.2 M7 15h10"],
    ["claude_sign_in", "Claude Code CLI", "Check installation and Claude account sign-in.", "M3 4h18v16H3z M7 9l3 3-3 3 M13 15h4"],
  ];
  const planner = "claude_sign_in";
  const voice = new Set(["microphone", "speech"]);
  const state = {};
  const attempts = new Set();
  const original = [el("drop-title").textContent, el("drop-hint").textContent];
  let panel = null;
  let timer;
  let checking;
  let signing;
  let visible = false;
  const signed = {
    claude_account: ["Signed in", "Claude is connected for desktop tasks."],
    missing: ["Missing", "Install Claude Code, then sign in and check again."],
    api_key: ["API key", "Use a Claude account. Run claude auth login in Terminal."],
    signed_out: ["Signed out", "Run claude auth login in Terminal, then check again."],
    unknown: ["Unknown", "Couldn’t verify sign-in. Try claude auth status in Terminal."],
  };

  function status(key) {
    const value = state[key];
    if (key === planner) return signed[value]?.[0] || "Checking…";
    if (value === true || value === "granted") return "Allowed";
    if (value === "denied") return "Denied";
    if (value === "unknown") return "Unknown";
    if (value === undefined) return "Checking…";
    return value === "not_determined" ? "Not asked" : "Off";
  }

  function ready(key) {
    return state[key] === true || state[key] === "granted" || state[key] === "claude_account";
  }

  function badge(node, key) {
    node.textContent = status(key);
    node.className = ready(key) ? "badge badge-positive" : "badge";
  }

  function paint() {
    for (const [key, title, hint] of rows) {
      badge(el(key + "-status"), key);
      const button = el(key);
      if (key === planner) {
        el(key + "-hint").textContent = signed[state[key]]?.[1] || hint;
        button.textContent = state[key] === "missing" ? "Install guide" : "Check sign-in";
      } else {
        button.textContent = voice.has(key) && state[key] === "not_determined"
          && !attempts.has(key) ? "Allow" : "Settings";
      }
      button.setAttribute("aria-label", button.textContent + " · " + title);
    }
    const required = rows.filter(([key]) => key !== "input_monitoring");
    const count = required.filter(([key]) => ready(key)).length;
    el("progress").textContent = count + " of " + required.length + " ready";
    el("finish").textContent = count === required.length ? "Finish setup" : "Finish later";
    if (panel) badge(el("panel-status"), panel);
  }

  function permissions() {
    if (!checking) checking = invoke("get_onboarding_status").then(result => {
      Object.assign(state, result);
    }).catch(() => {
      for (const [key] of rows) if (key !== planner) state[key] = "unknown";
    }).finally(() => { checking = null; paint(); });
    return checking;
  }
  function account() {
    if (!signing) signing = invoke("check_claude").then(result => {
      state[planner] = result;
    }).catch(() => { state[planner] = "unknown"; })
      .finally(() => { signing = null; paint(); });
    return signing;
  }
  function refresh() {
    return Promise.all([permissions(), account()]);
  }
  function openPane(key) {
    return invoke("open_system_settings", { pane: key === "speech" ? "speech_recognition" : key });
  }
  async function changePanel(key) {
    await invoke("setup_panel", { compact: !!key });
    panel = key;
    el("setup").classList.toggle("compact", !!key);
    for (const id of ["panel-help", "back"]) el(id).classList.toggle("hidden", !key);
    el("drop-title").textContent = key ? rows.find(row => row[0] === key)[1].split(" ·")[0] : original[0];
    el("drop-hint").textContent = key
      ? "Turn on Seadive. If missing, drag the icon above into the list or use + to add it." : original[1];
    paint();
    placeIcon();
  }
  function wire(id, action) {
    const button = el(id);
    button.onclick = async () => {
      button.disabled = true;
      el("setup-error").textContent = "";
      try { await action(); }
      catch (error) { el("setup-error").textContent = String(error); }
      finally { button.disabled = false; }
    };
  }
  for (const [key, title, hint, path] of rows) {
    // Only fixed application labels go into markup. Status text uses textContent.
    el("checks").insertAdjacentHTML("beforeend", `
      <div class="setup-step">
        <svg viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor"
          stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="${path}"/></svg>
        <div><strong>${title}</strong><span class="muted small-text" id="${key}-hint">${hint}</span></div>
        <span id="${key}-status" class="badge">Checking…</span>
        <button type="button" class="secondary small" id="${key}">Settings</button>
      </div>`);
    wire(key, async () => {
      if (key === planner) return state[key] === "missing" ? invoke("installation_guide") : account();
      if (voice.has(key) && state[key] === "not_determined" && !attempts.has(key)) {
        attempts.add(key);
        await invoke("request_permission", { kind: key });
        return permissions();
      }
      if (!voice.has(key)) await changePanel(key);
      await openPane(key);
    });
  }

  function placeIcon() {
    const { x, y, width, height } = el("app-icon").getBoundingClientRect();
    if (!width || !height) return;
    invoke("position_drag_icon", { rect: [x, y, width, height] })
      .catch(() => { el("setup-error").textContent = "Use Show in Finder to drag the app."; });
  }
  listen("bundle-drag", event => {
    if (event.payload) el("setup-error").textContent = event.payload;
    else el("drop-hint").textContent = "Drop Seadive.app into the permission list, then turn on its switch.";
  });
  new ResizeObserver(placeIcon).observe(el("drag-area"));
  el("setup").addEventListener("scroll", placeIcon);
  window.addEventListener("resize", placeIcon);
  wire("finder", () => invoke("reveal_seadive"));
  wire("reopen", () => openPane(panel));
  wire("back", () => changePanel(null));
  wire("refresh", refresh);
  wire("finish", () => invoke("complete_onboarding"));
  function setVisible(next) {
    visible = next;
    clearInterval(timer);
    if (!visible) {
      if (panel) changePanel(null).catch(() => {});
      return;
    }
    placeIcon();
    refresh();
    timer = setInterval(permissions, 2000);
  }
  window.addEventListener("focus", () => {
    if (!visible) setVisible(true);
    else if (panel) permissions();
    else refresh();
  });
  listen("visibility", event => setVisible(event.payload.visible));
  initTheme();
  paint();
  window.__TAURI__?.window?.getCurrentWindow().isVisible().then(setVisible).catch(() => {});
})();
