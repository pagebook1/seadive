(() => {
  const { invoke, listen, initTheme, formatCommand } = window.Seadive;

  const taskbarShell = document.getElementById("taskbar-shell");
  const taskbarRow = taskbarShell.querySelector(".taskbar-row");
  const compactRow = document.getElementById("compact-row");
  const compactDot = document.getElementById("compact-dot");
  const compactText = document.getElementById("compact-text");
  const islandDrawer = document.getElementById("island-drawer");
  const islandDrawerInner = islandDrawer.querySelector(".island-drawer-inner");
  const taskInput = document.getElementById("task-input");
  const waveformEl = document.getElementById("waveform");
  const micBtn = document.getElementById("mic-btn");
  const runBtn = document.getElementById("run-btn");
  const stopBtn = document.getElementById("stop-btn");
  const warningNotice = document.getElementById("warning-notice");
  const warningText = document.getElementById("warning-text");
  const warningDismiss = document.getElementById("warning-dismiss");
  const statusPanel = document.getElementById("status-panel");
  const statusText = document.getElementById("status-text");
  const readResult = document.getElementById("read-result");
  readResult.addEventListener("click", () => invoke("open_window", { label: "history" }));
  const statusBadge = document.getElementById("status-badge");
  const shimmerTrack = document.getElementById("shimmer-track");
  const confirmSheet = document.getElementById("confirm-sheet");
  const confirmCmd = document.getElementById("confirm-cmd");
  const confirmReason = document.getElementById("confirm-reason");
  const confirmStop = document.getElementById("confirm-stop");
  const confirmAllow = document.getElementById("confirm-allow");

  // Task state: "idle" | "transcribing" | "running" | "confirming".
  let state = "idle";
  // Voice input (live listening or push-to-talk) runs alongside the task state.
  let listening = false;
  let wasCompact = false;

  // Build 12 waveform bars.
  const BAR_COUNT = 12;
  const bars = [];
  for (let i = 0; i < BAR_COUNT; i += 1) {
    const bar = document.createElement("div");
    bar.className = "waveform-bar";
    waveformEl.appendChild(bar);
    bars.push(bar);
  }

  let resizeRafId = null;

  // Keep short direct launches in place instead of jumping to the corner and back.
  let planning = false;
  function isCompact() {
    return (state === "running" && planning) || state === "confirming";
  }

  function readCssNumber(tokenName) {
    const raw = getComputedStyle(document.documentElement)
      .getPropertyValue(tokenName)
      .trim();
    const parsed = Number.parseFloat(raw);
    return Number.isFinite(parsed) ? parsed : 0;
  }

  function measureIslandHeight(expanded, compact) {
    const padTop = readCssNumber("--island-pad-top");
    const padBottom = readCssNumber("--island-pad-bottom");
    const minShell = readCssNumber(compact ? "--island-compact-height" : "--island-idle-height");
    const maxShell = readCssNumber("--island-max-height");
    const bodyMaxHeight = readCssNumber("--island-body-max-height");

    let shellHeight = minShell;
    if (expanded) {
      const shellStyle = getComputedStyle(taskbarShell);
      const shellChrome =
        (Number.parseFloat(shellStyle.paddingTop) || 0) +
        (Number.parseFloat(shellStyle.paddingBottom) || 0) +
        (Number.parseFloat(shellStyle.borderTopWidth) || 0) +
        (Number.parseFloat(shellStyle.borderBottomWidth) || 0);
      const headRow = compact ? compactRow : taskbarRow;
      const rowHeight = headRow ? headRow.offsetHeight : 0;
      const drawerMargin = readCssNumber("--space-3");
      const drawerHeight = islandDrawerInner
        ? Math.min(bodyMaxHeight, islandDrawerInner.scrollHeight)
        : 0;
      shellHeight = Math.ceil(shellChrome + rowHeight + drawerMargin + drawerHeight);
    }

    const clampedShell = Math.max(minShell, Math.min(maxShell, shellHeight));
    return Math.ceil(padTop + clampedShell + padBottom);
  }

  function syncTaskbarSize() {
    const compact = isCompact();

    taskbarShell.classList.toggle("compact", compact);
    taskbarRow.classList.toggle("hidden", compact);
    compactRow.classList.toggle("hidden", !compact);

    // The compact pill opens its drawer only for the confirm sheet.
    const expanded = compact
      ? !confirmSheet.classList.contains("hidden")
      : !statusPanel.classList.contains("hidden") ||
        !confirmSheet.classList.contains("hidden") ||
        !warningNotice.classList.contains("hidden");

    islandDrawer.classList.toggle("open", expanded);
    islandDrawer.setAttribute("aria-hidden", String(!expanded));
    taskbarShell.classList.toggle("expanded", expanded);

    if (compact !== wasCompact) {
      wasCompact = compact;
      // Restart the enter animation for the new island shape.
      taskbarShell.classList.remove("island-enter");
      void taskbarShell.offsetWidth;
      taskbarShell.classList.add("island-enter");
    }

    if (resizeRafId !== null) {
      window.cancelAnimationFrame(resizeRafId);
      resizeRafId = null;
    }

    resizeRafId = window.requestAnimationFrame(() => {
      resizeRafId = null;
      const height = measureIslandHeight(expanded, compact);
      invoke("resize_taskbar", { expanded, height, compact }).catch(() => {});
    });
  }

  taskbarShell.addEventListener("animationend", () => {
    taskbarShell.classList.remove("island-enter");
  });

  // Critical warnings (stop-key watcher failure, blind capture, missing permission) stay on
  // the pill line for a while so step updates do not hide them at once.
  const PILL_WARNING_HOLD_MS = 6000;
  let pillWarningUntil = 0;

  function showPillWarning(message) {
    compactText.textContent = message;
    compactText.title = message;
    compactText.classList.add("warning");
    compactDot.classList.add("warning");
    pillWarningUntil = Date.now() + PILL_WARNING_HOLD_MS;
  }

  function clearPillWarning() {
    pillWarningUntil = 0;
    compactText.classList.remove("warning");
    compactDot.classList.remove("warning");
  }

  function showWarning(message) {
    if (!message) return;
    warningText.textContent = String(message);
    if (state !== "confirming") {
      // Also kept in the drawer so it is still readable when the island returns to normal.
      warningNotice.classList.remove("hidden");
    }
    if (isCompact()) {
      showPillWarning(`⚠ ${String(message)}`);
    }
    syncTaskbarSize();
  }

  function clearWarning() {
    warningText.textContent = "";
    warningNotice.classList.add("hidden");
    syncTaskbarSize();
  }

  function setCompactLine(text, force = false) {
    if (!text) return;
    if (!force && Date.now() < pillWarningUntil) return;
    clearPillWarning();
    compactText.textContent = text;
    compactText.title = text;
  }

  function setStatus(label, badgeText, badgeClass) {
    readResult.classList.add("hidden");
    if (label) {
      statusPanel.classList.remove("hidden");
      statusText.textContent = label;
      statusBadge.textContent = badgeText || "Running";
      statusBadge.className = `badge ${badgeClass || "badge-accent"}`;
    } else {
      statusPanel.classList.add("hidden");
    }
  }

  function renderControls() {
    const compact = isCompact();
    const isTranscribing = state === "transcribing";
    const isBusy = state !== "idle";

    micBtn.classList.toggle("recording", listening);
    micBtn.setAttribute("aria-pressed", String(listening));
    micBtn.title = listening ? "Stop listening" : "Start listening";
    waveformEl.classList.toggle("hidden", !listening || compact);
    taskInput.classList.toggle("hidden", listening && !compact);
    compactDot.classList.toggle("listening", listening);

    taskInput.disabled = isBusy;
    micBtn.disabled = isTranscribing;
    runBtn.classList.toggle("hidden", isBusy || listening);
    shimmerTrack.classList.toggle("hidden", !(state === "running" || isTranscribing));
  }

  function applyState(nextState, opts = {}) {
    if (nextState === "idle") planning = false;
    state = nextState;
    const isConfirming = state === "confirming";

    confirmSheet.classList.toggle("hidden", !isConfirming);
    if (isConfirming) {
      statusPanel.classList.add("hidden");
      warningNotice.classList.add("hidden");
      setCompactLine("Confirmation required", true);
      if (opts.confirmPayload) {
        confirmCmd.textContent = opts.confirmPayload.description || "";
        confirmReason.textContent =
          opts.confirmPayload.reason || "Confirm this action before Seadive proceeds.";
      }
    } else if (opts.label !== undefined) {
      setStatus(opts.label, opts.badgeText, opts.badgeClass);
      setCompactLine(opts.label);
    }

    if (!isCompact()) clearPillWarning();
    renderControls();
    syncTaskbarSize();
  }

  function setListening(next) {
    listening = Boolean(next);
    if (listening && !isCompact()) {
      setStatus("Say what you’d like to do.", "Listening", "badge-danger");
    }
    renderControls();
    syncTaskbarSize();
  }

  function showLiveWords(text, isFinal) {
    if (!text) return;
    if (isCompact()) {
      setCompactLine(`“${text}”`);
      return;
    }
    if (listening) {
      setStatus(text, isFinal ? "Heard" : "Listening", "badge-danger");
      syncTaskbarSize();
    }
  }

  function updateWaveform(level) {
    const clamped = Math.max(0, Math.min(1, Number(level) || 0));
    const center = (BAR_COUNT - 1) / 2;
    bars.forEach((bar, idx) => {
      const dist = Math.abs(idx - center) / center;
      const weight = 1 - dist * 0.55;
      const jitter = 0.75 + Math.random() * 0.5;
      const heightPct = Math.round(18 + clamped * 78 * weight * jitter);
      bar.style.height = `${Math.min(95, Math.max(15, heightPct))}%`;
    });
  }

  async function submitTask() {
    const text = taskInput.value.trim();
    if (!text || state !== "idle") return;
    clearWarning();
    applyState("running", {
      label: "Preparing task…",
      badgeText: "Running",
      badgeClass: "badge-accent",
    });
    try {
      await invoke("start_task", { task: text });
    } catch (err) {
      applyState("idle", {
        label: String(err),
        badgeText: "Error",
        badgeClass: "badge-danger",
      });
    }
  }

  function stopTask() {
    if (state === "confirming") {
      applyState("running");
      invoke("respond_confirm", { allow: false }).catch(() => {});
    }
    invoke("stop_task").catch(() => {});
  }

  // Preview the same local decision used on submit. Never delay Enter for a preview.
  let previewFrame;
  function previewAction() {
    cancelAnimationFrame(previewFrame);
    previewFrame = requestAnimationFrame(async () => {
      const task = taskInput.value.trim();
      const label = task ? await invoke("quick_label", { task }).catch(() => null) : null;
      if (taskInput.value.trim() !== task) return;
      runBtn.textContent = label || "Run";
      runBtn.title = label ? "One step · No screen capture or AI planning" : "Run task";
    });
  }
  taskInput.addEventListener("input", () => {
    if (state === "idle" && !listening) {
      setStatus(null);
      syncTaskbarSize();
    }
    previewAction();
  });
  runBtn.addEventListener("click", submitTask);
  warningDismiss.addEventListener("click", clearWarning);
  stopBtn.addEventListener("click", stopTask);

  micBtn.addEventListener("click", async () => {
    if (listening) {
      await invoke("stop_voice").catch(() => {});
    } else if (state !== "transcribing") {
      try {
        await invoke("start_voice");
      } catch (err) {
        applyState(state, {
          label: `Voice error: ${err}`,
          badgeText: "Error",
          badgeClass: "badge-danger",
        });
      }
    }
  });

  confirmAllow.addEventListener("click", () => {
    if (state !== "confirming") return;
    applyState("running");
    invoke("respond_confirm", { allow: true }).catch(() => {});
  });

  confirmStop.addEventListener("click", () => {
    if (state !== "confirming") return;
    stopTask();
  });

  taskInput.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter" && !ev.shiftKey) {
      ev.preventDefault();
      submitTask();
    }
  });

  window.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") {
      ev.preventDefault();
      if (state === "confirming" || state === "running") {
        stopTask();
      } else if (listening) {
        invoke("stop_voice").catch(() => {});
      } else if (state === "idle") {
        invoke("hide_taskbar").catch(() => {});
      }
    } else if (ev.key === "Enter" && state === "confirming") {
      const active = document.activeElement;
      if (active === confirmStop || active === stopBtn || active === confirmAllow) {
        return;
      }
      ev.preventDefault();
      applyState("running");
      invoke("respond_confirm", { allow: true }).catch(() => {});
    }
  });

  window.addEventListener("focus", () => {
    if (state === "idle" && !listening) {
      taskInput.focus();
    }
  });

  async function init() {
    await Promise.all([
      listen("visibility", (ev) => {
        const visible = Boolean(ev.payload?.visible);
        if (!visible && state === "idle" && !listening) {
          // Overlay visibility changes can arrive just after a terminal event.
          // Keep the answer available until the next task or edit.
          warningNotice.classList.add("hidden");
          syncTaskbarSize();
        } else if (visible) {
          syncTaskbarSize();
        }
      }),
      listen("voice", (ev) => {
        const st = ev.payload?.state || "idle";
        const message = ev.payload?.message || ev.payload?.error || "";

        if (st === "recording" || st === "listening" || st === "starting") {
          if (!isCompact()) clearWarning();
          setListening(true);
        } else if (st === "transcribing") {
          listening = false;
          applyState("transcribing", {
            label: message || "Transcribing voice…",
            badgeText: "Voice",
            badgeClass: "badge-accent",
          });
        } else if (st === "error") {
          listening = false;
          applyState(state === "transcribing" ? "idle" : state, {
            label: message || "Voice error",
            badgeText: "Error",
            badgeClass: "badge-danger",
          });
        } else if (st === "idle") {
          const wasListening = listening;
          listening = false;
          if (state === "transcribing") {
            applyState("idle", {
              label: message || null,
              badgeText: message ? "Voice" : undefined,
              badgeClass: message ? "badge-warning" : undefined,
            });
          } else if (wasListening && state === "idle") {
            applyState("idle", {
              label: message || null,
              badgeText: "Voice",
              badgeClass: "badge-warning",
            });
          } else {
            renderControls();
            syncTaskbarSize();
          }
        }
      }),
      listen("voice-level", (ev) => {
        if (listening) {
          updateWaveform(ev.payload);
        }
      }),
      listen("voice-partial", (ev) => {
        showLiveWords(ev.payload?.text || "", Boolean(ev.payload?.final));
      }),
      listen("voice-transcript", (ev) => {
        if (ev.payload && ev.payload.text) {
          taskInput.value = ev.payload.text;
          previewAction();
        }
      }),
      listen("agent-warning", (ev) => {
        if (ev.payload && ev.payload.message) {
          showWarning(ev.payload.message);
        }
      }),
      listen("confirm-request", (ev) => {
        applyState("confirming", { confirmPayload: ev.payload || {} });
      }),
      listen("confirm-resolved", () => {
        if (state === "confirming") {
          applyState("running");
        }
      }),
      listen("agent", (ev) => {
        const msg = ev.payload;
        if (!msg || !msg.type) return;

        switch (msg.type) {
          case "started":
            clearWarning();
            applyState("running", {
              label: `Starting: ${msg.data?.task || ""}`,
              badgeText: "Running",
              badgeClass: "badge-accent",
            });
            break;
          case "thinking":
            planning = true;
            applyState(state === "confirming" ? "confirming" : "running", {
              label: `Thinking (turn ${msg.data?.turn || 1})…`,
              badgeText: "Thinking",
              badgeClass: "badge-accent",
            });
            break;
          case "step": {
            const desc = formatCommand(msg.data?.cmd);
            const statusType = msg.data?.status?.type;
            if (statusType === "about") {
              applyState("running", {
                label: desc,
                badgeText: `Step ${msg.data?.n || ""}`,
                badgeClass: "badge-accent",
              });
            } else if (statusType === "skipped") {
              applyState("running", {
                label: `Skipped: ${desc}`,
                badgeText: "Skipped",
                badgeClass: "badge-warning",
              });
            } else if (statusType === "failed") {
              applyState("running", {
                label: `Failed: ${desc}`,
                badgeText: "Step failed",
                badgeClass: "badge-danger",
              });
            }
            break;
          }
          case "said":
            applyState("running", {
              label: String(msg.data || ""),
              badgeText: "Seadive",
              badgeClass: "badge-accent",
            });
            break;
          case "revised":
            applyState("running", {
              label: `Revising: ${String(msg.data || "")}`,
              badgeText: "Revising",
              badgeClass: "badge-accent",
            });
            break;
          case "clarifying":
            planning = false;
            applyState("running", {
              label: String(msg.data || "Listening for your answer…"),
              badgeText: "Listening",
              badgeClass: "badge-warning",
            });
            break;
          case "asked":
            applyState("idle", {
              label: String(msg.data || "Needs your input"),
              badgeText: "Question",
              badgeClass: "badge-warning",
            });
            break;
          case "finished": {
            const answer = msg.data?.summary || "Task complete";
            const partial = /^\s*partial:/i.test(answer);
            const long = answer.length > 120 || answer.includes("\n");
            applyState("idle", {
              label: long ? Array.from(answer).slice(0, 95).join("").trimEnd() + "…" : answer,
              badgeText: partial ? "Partial" : "Done",
              badgeClass: partial ? "badge-warning" : "badge-positive",
            });
            readResult.classList.toggle("hidden", !long);
            syncTaskbarSize();
            break;
          }
          case "failed":
            applyState("idle", {
              label: msg.data?.error || "Task failed",
              badgeText: "Failed",
              badgeClass: "badge-danger",
            });
            break;
          case "stopped":
            applyState("idle", {
              label: "Task stopped",
              badgeText: "Stopped",
              badgeClass: "badge-warning",
            });
            break;
          default:
            break;
        }
      }),
    ]);

    await initTheme();
    renderControls();
    syncTaskbarSize();
  }

  init();
})();
