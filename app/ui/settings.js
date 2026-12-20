(() => {
  const { invoke, initTheme, applyAppearance } = window.Seadive;

  const modelEl = document.getElementById("set-model");
  const shortcutEl = document.getElementById("set-shortcut");
  const confirmEl = document.getElementById("set-confirm");
  const autostartEl = document.getElementById("set-autostart");
  const appearanceEl = document.getElementById("set-appearance");
  const rerunBtn = document.getElementById("rerun-onboarding");
  const saveIndicator = document.getElementById("save-indicator");

  let currentSettings = null;
  let indicatorTimer = null;

  function showSaved() {
    saveIndicator.classList.remove("hidden");
    if (indicatorTimer) clearTimeout(indicatorTimer);
    indicatorTimer = setTimeout(() => {
      saveIndicator.classList.add("hidden");
    }, 1500);
  }

  function populate(s) {
    currentSettings = s;
    modelEl.value = s.model || "claude-sonnet-5-5";
    shortcutEl.value = s.shortcut || "Alt+Space";
    confirmEl.checked = Boolean(s.confirm_risky);
    autostartEl.checked = Boolean(s.launch_at_login);
    appearanceEl.value = s.appearance || "system";
  }

  async function persist() {
    if (!currentSettings) return;
    const updated = {
      ...currentSettings,
      model: modelEl.value,
      shortcut: shortcutEl.value.trim() || "Alt+Space",
      confirm_risky: confirmEl.checked,
      launch_at_login: autostartEl.checked,
      appearance: appearanceEl.value,
    };
    currentSettings = updated;
    applyAppearance(updated.appearance);
    try {
      await invoke("save_settings", { newSettings: updated });
      showSaved();
    } catch (err) {
      console.error("Failed to save settings:", err);
    }
  }

  [modelEl, confirmEl, autostartEl, appearanceEl].forEach((el) => {
    el.addEventListener("change", persist);
  });
  shortcutEl.addEventListener("change", persist);

  rerunBtn.addEventListener("click", () => {
    invoke("open_window", { label: "onboarding" }).catch(() => {});
  });

  async function init() {
    await initTheme();
    try {
      const s = await invoke("get_settings");
      populate(s);
    } catch (err) {
      console.error("Failed to load settings:", err);
    }
  }

  init();
})();
