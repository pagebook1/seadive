(() => {
  const { listen, initTheme } = window.Seadive;

  const cursorEl = document.getElementById("agent-cursor");
  const rippleEl = document.getElementById("click-ripple");
  const pendingTimers = new Set();

  function schedule(fn, delayMs) {
    const id = setTimeout(() => {
      pendingTimers.delete(id);
      fn();
    }, delayMs);
    pendingTimers.add(id);
  }

  function clearPendingTimers() {
    for (const id of pendingTimers) {
      clearTimeout(id);
    }
    pendingTimers.clear();
  }

  function moveCursor(x, y) {
    cursorEl.style.setProperty("--cursor-x", String(Math.round(x)));
    cursorEl.style.setProperty("--cursor-y", String(Math.round(y)));
    cursorEl.classList.add("visible");
  }

  function playRipple(x, y) {
    rippleEl.style.setProperty("--ripple-x", String(Math.round(x)));
    rippleEl.style.setProperty("--ripple-y", String(Math.round(y)));
    rippleEl.classList.remove("animate");
    // Force reflow to restart animation cleanly.
    void rippleEl.offsetWidth;
    rippleEl.classList.add("animate");
  }

  async function init() {
    await Promise.all([
      listen("overlay-target", (ev) => {
        const target = ev.payload;
        if (!target) return;
        clearPendingTimers();
        moveCursor(target.x, target.y);

        if (target.action === "click" || target.action === "double" || target.action === "right") {
          schedule(() => playRipple(target.x, target.y), 180);
        } else if (target.action === "drag" && typeof target.x2 === "number" && typeof target.y2 === "number") {
          schedule(() => moveCursor(target.x2, target.y2), 220);
        }
      }),
      listen("overlay-hide", () => {
        clearPendingTimers();
        cursorEl.classList.remove("visible");
        rippleEl.classList.remove("animate");
      }),
    ]);

    await initTheme();
  }

  init();
})();
