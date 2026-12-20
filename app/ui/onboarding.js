(() => {
  const { invoke, listen, initTheme } = window.Seadive;

  const stepCounter = document.getElementById("step-counter");
  const stepDots = document.getElementById("step-dots");
  const stepContent = document.getElementById("step-content");
  const prevBtn = document.getElementById("prev-btn");
  const skipBtn = document.getElementById("skip-btn");
  const nextBtn = document.getElementById("next-btn");

  const TOTAL_STEPS = 7;
  let currentStep = 0;
  let status = {
    screen_recording: false,
    accessibility: false,
    input_monitoring: false,
    microphone: "not_determined",
    speech: "not_determined",
    claude_sign_in: "unknown",
  };
  let pollTimer = null;
  let isVisible = false;
  let sawVisibilityEvent = false;

  function permBadge(val) {
    if (val === true || val === "granted") {
      return '<span class="badge badge-positive">Granted</span>';
    }
    if (val === "denied") {
      return '<span class="badge badge-danger">Denied</span>';
    }
    return '<span class="badge badge-warning">Required</span>';
  }

  function claudeBadge(signIn) {
    switch (signIn) {
      case "claude_account":
        return '<span class="badge badge-positive">Signed in (Claude account)</span>';
      case "api_key":
        return '<span class="badge badge-warning">API key detected (use Claude account)</span>';
      case "signed_out":
        return '<span class="badge badge-warning">Signed out</span>';
      case "missing":
        return '<span class="badge badge-danger">Claude CLI not found</span>';
      default:
        return '<span class="badge">Checking…</span>';
    }
  }

  function renderDots() {
    stepDots.innerHTML = "";
    for (let i = 0; i < TOTAL_STEPS; i += 1) {
      const dot = document.createElement("span");
      dot.className = "step-dot";
      if (i === currentStep) dot.classList.add("active");
      else if (i < currentStep) dot.classList.add("done");
      stepDots.appendChild(dot);
    }
  }

  function renderStep() {
    stepCounter.textContent = `Step ${currentStep + 1} of ${TOTAL_STEPS}`;
    renderDots();
    prevBtn.disabled = currentStep === 0;
    nextBtn.textContent = currentStep === TOTAL_STEPS - 1 ? "Finish" : "Continue";

    switch (currentStep) {
      case 0:
        stepContent.innerHTML = `
          <h1>Welcome to Seadive</h1>
          <p class="muted">
            Type a task in the menu bar or tap <code>⌥Space</code> to speak.
            Seadive can start while you’re talking. Keep speaking to change your request.
          </p>
          <div class="card card-raised stack">
            <div><strong>Before your first task</strong></div>
            <div class="muted small-text">
              We’ll check your Mac’s permissions for screen access, controls, voice input
              and the double-Esc stop shortcut. Then we’ll check your Claude Code sign-in.
            </div>
          </div>
        `;
        break;

      case 1:
        stepContent.innerHTML = `
          <h2>Screen Recording</h2>
          <p class="muted">
            Allows Seadive to capture screenshots of your main display so Claude can see what is on screen.
          </p>
          <div class="perm-status-box">
            <strong>Screen Recording</strong>
            ${permBadge(status.screen_recording)}
          </div>
          <div class="onboarding-actions">
            <button id="act-req-screen" class="primary" type="button">Request Permission</button>
            <button id="act-open-screen" class="secondary" type="button">Open System Settings</button>
          </div>
        `;
        document.getElementById("act-req-screen").onclick = () =>
          invoke("request_permission", { kind: "screen_recording" }).catch(() => {});
        document.getElementById("act-open-screen").onclick = () =>
          invoke("open_system_settings", { pane: "screen_recording" }).catch(() => {});
        break;

      case 2:
        stepContent.innerHTML = `
          <h2>Accessibility</h2>
          <p class="muted">
            Allows Seadive to move the pointer, click, and type when you run tasks.
          </p>
          <div class="perm-status-box">
            <strong>Accessibility</strong>
            ${permBadge(status.accessibility)}
          </div>
          <div class="onboarding-actions">
            <button id="act-req-acc" class="primary" type="button">Request Permission</button>
            <button id="act-open-acc" class="secondary" type="button">Open System Settings</button>
          </div>
        `;
        document.getElementById("act-req-acc").onclick = () =>
          invoke("request_permission", { kind: "accessibility" }).catch(() => {});
        document.getElementById("act-open-acc").onclick = () =>
          invoke("open_system_settings", { pane: "accessibility" }).catch(() => {});
        break;

      case 3:
        stepContent.innerHTML = `
          <h2>Input Monitoring</h2>
          <p class="muted">
            Enables the global double-Esc emergency stop from any application so you always stay in control.
          </p>
          <div class="perm-status-box">
            <strong>Input Monitoring</strong>
            ${permBadge(status.input_monitoring)}
          </div>
          <div class="onboarding-actions">
            <button id="act-open-input" class="primary" type="button">Open System Settings</button>
          </div>
        `;
        document.getElementById("act-open-input").onclick = () =>
          invoke("open_system_settings", { pane: "input_monitoring" }).catch(() => {});
        break;

      case 4:
        stepContent.innerHTML = `
          <h2>Microphone &amp; Speech Recognition</h2>
          <p class="muted">
            Powers push-to-talk voice tasks (hold <code>⌥Space</code>). Transcription runs 100% on-device using macOS Speech.
          </p>
          <div class="perm-status-box">
            <strong>Microphone</strong>
            ${permBadge(status.microphone)}
          </div>
          <div class="perm-status-box">
            <strong>Speech Recognition</strong>
            ${permBadge(status.speech)}
          </div>
          <div class="onboarding-actions">
            <button id="act-req-mic" class="primary small" type="button">Request Microphone</button>
            <button id="act-req-speech" class="primary small" type="button">Request Speech</button>
            <button id="act-open-mic" class="secondary small" type="button">Microphone Settings</button>
            <button id="act-open-speech" class="secondary small" type="button">Speech Settings</button>
          </div>
        `;
        document.getElementById("act-req-mic").onclick = () =>
          invoke("request_permission", { kind: "microphone" }).catch(() => {});
        document.getElementById("act-req-speech").onclick = () =>
          invoke("request_permission", { kind: "speech" }).catch(() => {});
        document.getElementById("act-open-mic").onclick = () =>
          invoke("open_system_settings", { pane: "microphone" }).catch(() => {});
        document.getElementById("act-open-speech").onclick = () =>
          invoke("open_system_settings", { pane: "speech_recognition" }).catch(() => {});
        break;

      case 5:
        stepContent.innerHTML = `
          <h2>Claude Code Sign-In</h2>
          <p class="muted">
            Seadive plans using your local <code>claude</code> CLI subscription—no API key required.
            If you are not signed in yet, run <code>claude login</code> in Terminal.
          </p>
          <div class="perm-status-box">
            <strong>Claude Code CLI</strong>
            ${claudeBadge(status.claude_sign_in)}
          </div>
          <div class="onboarding-actions">
            <button id="act-refresh-claude" class="secondary" type="button">Check Again</button>
          </div>
        `;
        document.getElementById("act-refresh-claude").onclick = () => refreshStatus();
        break;

      case 6:
        stepContent.innerHTML = `
          <h2>Try a Task</h2>
          <p class="muted">
            Try typing “Open Safari” in the task bar. To stop a task, click Stop or press
            <code>Esc</code> twice.
          </p>
          <div class="onboarding-actions">
            <button id="act-try-task" class="primary" type="button">Open Task Bar</button>
          </div>
        `;
        document.getElementById("act-try-task").onclick = async () => {
          await invoke("complete_onboarding").catch(() => {});
          await invoke("open_window", { label: "taskbar" }).catch(() => {});
        };
        break;

      default:
        break;
    }
  }

  function statusChanged(prev, next) {
    return (
      prev.screen_recording !== next.screen_recording ||
      prev.accessibility !== next.accessibility ||
      prev.input_monitoring !== next.input_monitoring ||
      prev.microphone !== next.microphone ||
      prev.speech !== next.speech ||
      prev.claude_sign_in !== next.claude_sign_in
    );
  }

  async function refreshStatus() {
    try {
      const next = await invoke("get_onboarding_status");
      if (next && statusChanged(status, next)) {
        status = next;
        renderStep();
      }
    } catch (_) {
      // Keep previous status if backend call fails transiently.
    }
  }

  prevBtn.addEventListener("click", () => {
    if (currentStep > 0) {
      currentStep -= 1;
      renderStep();
    }
  });

  nextBtn.addEventListener("click", async () => {
    if (currentStep < TOTAL_STEPS - 1) {
      currentStep += 1;
      renderStep();
    } else {
      await invoke("complete_onboarding").catch(() => {});
    }
  });

  skipBtn.addEventListener("click", async () => {
    await invoke("complete_onboarding").catch(() => {});
  });

  function stopPolling() {
    if (pollTimer) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  function startPolling() {
    stopPolling();
    pollTimer = setInterval(() => {
      if (isVisible) {
        refreshStatus();
      }
    }, 2000);
  }

  function handleVisibility(visible) {
    const nextVisible = Boolean(visible);
    if (nextVisible === isVisible) return;
    isVisible = nextVisible;
    if (isVisible) {
      currentStep = 0;
      renderStep();
      refreshStatus();
      startPolling();
    } else {
      stopPolling();
    }
  }

  async function checkInitialVisibility() {
    try {
      const winApi = window.__TAURI__ && window.__TAURI__.window;
      if (winApi && typeof winApi.getCurrentWindow === "function") {
        const current = winApi.getCurrentWindow();
        if (current && typeof current.isVisible === "function") {
          return Boolean(await current.isVisible());
        }
      }
    } catch (_) {
      // Window API unavailable; wait for visibility event.
    }
    return false;
  }

  async function init() {
    await listen("visibility", (ev) => {
      sawVisibilityEvent = true;
      handleVisibility(ev.payload && ev.payload.visible);
    });

    await initTheme();
    renderStep();

    const initialVisible = await checkInitialVisibility();
    if (!sawVisibilityEvent && initialVisible) {
      handleVisibility(true);
    }
  }

  init();
})();
