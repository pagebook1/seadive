(() => {
  const { invoke, listen, initTheme, formatTime, modelLabel } = window.Seadive;

  const taskListEl = document.getElementById("task-list");
  const taskDetailEl = document.getElementById("task-detail");
  const clearBtn = document.getElementById("clear-btn");

  let tasks = [];
  let selectedId = null;

  function statusBadgeClass(status) {
    switch (status) {
      case "finished":
        return "badge-positive";
      case "failed":
        return "badge-danger";
      case "stopped":
      case "partial":
      case "asked":
      case "needs_permission":
        return "badge-warning";
      case "interrupted":
        return "";
      default:
        return "badge-accent";
    }
  }

  function statusLabel(status) {
    switch (status) {
      case "needs_permission":
        return "Needs permission";
      case "interrupted":
        return "Interrupted";
      default:
        return status;
    }
  }

  function escapeHtml(str) {
    return String(str || "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function renderList() {
    taskListEl.innerHTML = "";
    if (!tasks.length) {
      taskListEl.innerHTML = '<div class="empty-state"><div class="muted small-text">No tasks yet</div></div>';
      return;
    }

    tasks.forEach((t) => {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = `history-item${t.id === selectedId ? " selected" : ""}`;
      btn.innerHTML = `
        <div class="history-item-title">${escapeHtml(t.task)}</div>
        <div class="history-item-meta">
          <span>${escapeHtml(formatTime(t.started_at))}</span>
          ${t.model ? `<span class="badge">${escapeHtml(modelLabel(t.model))}</span>` : ""}
          <span class="badge${statusBadgeClass(t.status) ? ` ${statusBadgeClass(t.status)}` : ""}">${escapeHtml(statusLabel(t.status))}</span>
        </div>
        ${t.result ? `<div class="muted small-text">${escapeHtml(t.result.slice(0, 72))}</div>` : ""}
      `;
      btn.addEventListener("click", () => selectTask(t.id));
      taskListEl.appendChild(btn);
    });
  }

  async function selectTask(id) {
    selectedId = id;
    renderList();

    try {
      const detail = await invoke("get_task", { id });
      if (!detail) {
        renderEmptyDetail();
        return;
      }
      renderDetail(detail);
    } catch (err) {
      taskDetailEl.innerHTML = `<div class="empty-state"><p class="muted">Failed to load task: ${escapeHtml(err)}</p></div>`;
    }
  }

  function renderEmptyDetail() {
    taskDetailEl.innerHTML = `
      <div class="empty-state">
        <h3>No task selected</h3>
        <p class="muted">Select a past task on the left to inspect its steps and screen thumbnails.</p>
      </div>
    `;
  }

  function renderDetail(detail) {
    const s = detail.summary;
    taskDetailEl.innerHTML = `
      <header class="page-header">
        <div class="stack">
          <h2>${escapeHtml(s.task)}</h2>
          <div class="onboarding-actions">
            <span class="badge${statusBadgeClass(s.status) ? ` ${statusBadgeClass(s.status)}` : ""}">${escapeHtml(statusLabel(s.status))}</span>
            <span class="badge" title="${escapeHtml(s.model)}">${escapeHtml(modelLabel(s.model))}</span>
            <span class="muted small-text">${escapeHtml(formatTime(s.started_at))}</span>
          </div>
          ${s.result ? `<p class="muted">${escapeHtml(s.result).replace(/\n/g, "<br>")}</p>` : ""}
        </div>
        <button id="delete-task-btn" class="danger-button small" type="button">Delete</button>
      </header>
      <section id="steps-container" class="step-list"></section>
    `;

    document.getElementById("delete-task-btn").addEventListener("click", async () => {
      await invoke("delete_task", { id: s.id }).catch(() => {});
      selectedId = null;
      await loadTasks();
    });

    const stepsContainer = document.getElementById("steps-container");
    if (!detail.steps.length) {
      stepsContainer.innerHTML = '<div class="card muted">No steps recorded for this task.</div>';
      return;
    }

    detail.steps.forEach((step) => {
      const card = document.createElement("article");
      card.className = "step-card";
      card.innerHTML = `
        <div class="step-info">
          <div class="onboarding-actions">
            <span class="badge">Step ${step.n}</span>
            <span class="badge badge-accent mono">${escapeHtml(step.kind)}</span>
            <span class="badge ${statusBadgeClass(step.status === "done" ? "finished" : step.status)}">${escapeHtml(step.status)}</span>
          </div>
          <div>${escapeHtml(step.detail)}</div>
        </div>
      `;

      if (step.thumb_path) {
        const img = document.createElement("img");
        img.className = "step-thumb";
        img.alt = `Step ${step.n} screenshot thumbnail`;
        card.appendChild(img);
        invoke("get_thumbnail", { path: step.thumb_path })
          .then((dataUrl) => {
            img.src = dataUrl;
          })
          .catch(() => {
            img.remove();
          });
      }

      stepsContainer.appendChild(card);
    });
  }

  async function loadTasks() {
    try {
      tasks = await invoke("list_tasks");
      if (selectedId && !tasks.some((t) => t.id === selectedId)) {
        selectedId = null;
      }
      if (!selectedId && tasks.length) {
        selectedId = tasks[0].id;
      }
      renderList();
      if (selectedId) {
        const detail = await invoke("get_task", { id: selectedId });
        if (detail) renderDetail(detail);
        else renderEmptyDetail();
      } else {
        renderEmptyDetail();
      }
    } catch (err) {
      taskListEl.innerHTML = `<div class="empty-state"><p class="muted">${escapeHtml(err)}</p></div>`;
    }
  }

  clearBtn.addEventListener("click", async () => {
    await invoke("clear_history").catch(() => {});
    selectedId = null;
    await loadTasks();
  });

  async function init() {
    await listen("visibility", (event) => {
      if (event.payload?.visible) {
        selectedId = null;
        loadTasks();
      }
    });
    await listen("history-updated", () => loadTasks());
    await initTheme();
    await loadTasks();
  }

  init();
})();
