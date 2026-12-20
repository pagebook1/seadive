(() => {
  const { invoke, listen, initTheme } = window.Seadive;
  const byId = (id) => document.getElementById(id);
  const error = byId("error");
  const finish = byId("finish");

  const pages = {
    voice: {
      title: "Speak a task",
      description: "Allow both permissions to use voice. Hold Option + Space to talk or tap it to toggle listening. You can change the shortcut in Settings.",
      rows: [
        ["microphone", "Microphone", "Hear your voice while listening."],
        ["speech", "Speech Recognition", "Use Apple Speech to turn your words into text."],
      ],
      guide: "Try saying “Launch Calculator”. If macOS asks you to restart Seadive after a change, quit and reopen it.",
    },
    desktop: {
      title: "Let Seadive control your Mac",
      description: "For multi-step tasks, Claude Code can receive your request and screenshots. Use Stop to interrupt a task.",
      rows: [
        ["claude_sign_in", "Claude Code", "Plan actions with your Claude account."],
        ["screen_recording", "Screen Recording", "Capture your main display for planning."],
        ["accessibility", "Accessibility", "Move the pointer, click and type."],
        ["input_monitoring", "Input Monitoring", "Optional. Press Esc twice to stop from any app."],
      ],
      guide: "Install Claude Code and run claude auth login in Terminal to sign in with your Claude account. Then check again.",
    },
  };
  const signInLabels = {
    claude_account: "Signed in",
    api_key: "API key detected",
    signed_out: "Signed out",
    missing: "CLI missing",
    unknown: "Unknown",
  };

  let page = null;
  let revision = 0;
  const requested = new Set();

  function updateRow(kind, value) {
    const planner = kind === "claude_sign_in";
    const granted = value === true || value === "granted" || value === "claude_account";
    const badge = byId(kind + "-status");
    badge.className = granted ? "badge badge-positive" : "badge";
    badge.textContent = planner ? signInLabels[value] || "Unknown"
      : granted ? "Granted" : value === "denied" ? "Denied" : "Off";
    if (granted || value === "denied") requested.add(kind);
    const button = byId(kind);
    button.dataset.action = planner ? "refresh"
      : kind === "input_monitoring" || requested.has(kind) ? "settings" : "allow";
    button.textContent = { refresh: "Check again", settings: "Settings", allow: "Allow" }[button.dataset.action];
    button.disabled = false;
    if (planner) {
      byId("guide").textContent = granted
        ? "Enable Seadive in System Settings when prompted. Restart Seadive if macOS asks."
        : pages.desktop.guide;
    }
  }

  async function refresh() {
    if (!page) return;
    const id = ++revision;
    try {
      const status = await invoke("get_onboarding_status");
      if (id !== revision) return;
      for (const [kind] of page.rows) updateRow(kind, status[kind]);
      error.textContent = "";
    } catch {
      if (id !== revision) return;
      error.textContent = "Couldn’t check setup. Choose Check again to retry.";
      for (const [kind] of page.rows) {
        byId(kind + "-status").textContent = "Unknown";
        byId(kind).dataset.action = "refresh";
        byId(kind).textContent = "Check again";
        byId(kind).disabled = false;
      }
    }
  }

  async function act(kind, button) {
    const active = page;
    error.textContent = "";
    button.disabled = true;
    try {
      if (button.dataset.action === "allow") {
        await invoke("request_permission", { kind });
        requested.add(kind);
      } else if (button.dataset.action === "settings") {
        await invoke("open_system_settings", { pane: kind === "speech" ? "speech_recognition" : kind });
      }
      if (active === page) await refresh();
    } catch {
      if (active === page) {
        requested.add(kind);
        button.dataset.action = "settings";
        button.textContent = "Settings";
        error.textContent = "Check Seadive’s access under System Settings → Privacy & Security.";
      }
    } finally {
      button.disabled = false;
    }
  }

  function show(next) {
    revision += 1;
    page = next;
    error.textContent = "";
    byId("welcome").classList.toggle("hidden", !!page);
    byId("options").classList.toggle("hidden", !page);
    byId("back").classList.toggle("hidden", !page);
    if (!page) {
      byId("welcome").querySelector("h1").focus();
      return;
    }
    byId("title").textContent = page.title;
    byId("description").textContent = page.description;
    byId("guide").textContent = page.guide;
    byId("permissions").innerHTML = page.rows.map(([kind, label, hint]) => `
      <div class="setting-row">
        <div class="setting-label">
          <strong>${label}</strong>
          <span class="muted small-text">${hint}</span>
        </div>
        <div class="row">
          <span id="${kind}-status" class="badge" aria-live="polite">Checking…</span>
          <button type="button" id="${kind}" class="secondary small" aria-description="${label}" disabled>Check again</button>
        </div>
      </div>`).join("");
    for (const [kind] of page.rows) {
      const button = byId(kind);
      button.onclick = () => act(kind, button);
    }
    byId("title").focus();
    refresh();
  }

  byId("voice").onclick = () => show(pages.voice);
  byId("desktop").onclick = () => show(pages.desktop);
  byId("back").onclick = () => show(null);
  finish.onclick = async () => {
    finish.disabled = true;
    try {
      await invoke("complete_onboarding");
      await invoke("open_window", { label: "taskbar" });
    } catch {
      error.textContent = "Couldn’t finish setup. Try again or choose New task from the menu bar.";
    } finally {
      finish.disabled = false;
    }
  };

  window.addEventListener("focus", refresh);
  listen("visibility", () => show(null));
  initTheme();
})();
