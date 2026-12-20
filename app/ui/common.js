// Shared helpers for all Seadive Tauri 2 views (no bundler).

window.Seadive = (() => {
  const tauri = window.__TAURI__ || {};
  const core = tauri.core || {};
  const eventApi = tauri.event || {};

  function invoke(cmd, args = {}) {
    if (!core.invoke) {
      return Promise.reject(new Error("Tauri API unavailable"));
    }
    return core.invoke(cmd, args);
  }

  function listen(name, handler) {
    if (!eventApi.listen) {
      return Promise.resolve(() => {});
    }
    return eventApi.listen(name, handler);
  }

  let currentAppearance = "system";
  const lightMedia = window.matchMedia("(prefers-color-scheme: light)");

  function applyAppearance(appearance) {
    currentAppearance = appearance || "system";
    const resolved =
      currentAppearance === "system"
        ? lightMedia.matches
          ? "light"
          : "dark"
        : currentAppearance;

    if (resolved === "light") {
      document.documentElement.setAttribute("data-theme", "light");
    } else {
      document.documentElement.removeAttribute("data-theme");
    }
  }

  lightMedia.addEventListener("change", () => {
    if (currentAppearance === "system") {
      applyAppearance("system");
    }
  });

  async function initTheme() {
    await listen("settings-changed", (ev) => {
      if (ev && ev.payload && ev.payload.appearance) {
        applyAppearance(ev.payload.appearance);
      }
    });
    try {
      const settings = await invoke("get_settings");
      applyAppearance(settings.appearance);
    } catch (_) {
      applyAppearance("system");
    }
  }

  function formatCommand(cmd) {
    if (!cmd || !cmd.kind) return "Working…";
    switch (cmd.kind) {
      case "move":
        return `Moving to (${cmd.x}, ${cmd.y})`;
      case "click":
        return `Clicking (${cmd.x}, ${cmd.y})`;
      case "double":
        return `Double-clicking (${cmd.x}, ${cmd.y})`;
      case "right":
        return `Right-clicking (${cmd.x}, ${cmd.y})`;
      case "drag":
        return `Dragging to (${cmd.x2}, ${cmd.y2})`;
      case "scroll":
        return `Scrolling at (${cmd.x}, ${cmd.y})`;
      case "type":
        return `Typing "${(cmd.text || "").slice(0, 36)}"`;
      case "key":
        return `Pressing ${cmd.combo}`;
      case "url":
        return `Opening ${cmd.url}`;
      case "press":
        return `Pressing element ${cmd.id}`;
      case "open":
        return `Opening ${cmd.app}`;
      case "wait":
        return `Waiting ${cmd.ms} ms`;
      case "say":
        return cmd.text || "";
      case "ask":
        return cmd.question || "Needs your input";
      case "done":
        return cmd.summary || "Done";
      default:
        return "Working…";
    }
  }

  const MODEL_NAMES = {
    "on-device": "Direct",
    "claude-haiku-5-5": "Haiku 5.5",
    "claude-sonnet-5-5": "Sonnet 5.5",
    "claude-opus-5-5": "Opus 5.5",
  };

  function modelLabel(model) {
    if (!model) return "";
    return MODEL_NAMES[model] || String(model);
  }

  function formatTime(iso) {
    if (!iso) return "";
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return iso;
    return d.toLocaleString(undefined, {
      month: "short",
      day: "numeric",
      hour: "numeric",
      minute: "2-digit",
    });
  }

  return {
    invoke,
    listen,
    applyAppearance,
    initTheme,
    formatCommand,
    formatTime,
    modelLabel,
  };
})();
