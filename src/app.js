const { invoke } = window.__TAURI__.core;
const { getCurrentWindow } = window.__TAURI__.window;

const LETTERS = "SNYXWVUTRQPOLMKJIHFED".split("").map((c) => `${c}:`);
let appState = null;
let discoveredSharesCache = [];

const $ = (id) => document.getElementById(id);

function showToast(msg) {
  const t = $("toast");
  t.textContent = msg;
  t.classList.remove("hidden");
  clearTimeout(window.__toastTimer);
  window.__toastTimer = setTimeout(() => t.classList.add("hidden"), 3000);
}

function formatBytes(bytes) {
  if (!bytes || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let idx = 0;
  let val = bytes;
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024;
    idx++;
  }
  return `${val.toFixed(idx >= 2 ? 1 : 0)} ${units[idx]}`;
}

function parseShareInput(raw) {
  const seen = new Set();
  const list = [];
  for (const part of String(raw || "").split(/[,;，]+/)) {
    const cleaned = part.trim().replace(/^[\\/]+|[\\/]+$/g, "");
    if (!cleaned) continue;
    const key = cleaned.toLowerCase();
    if (!seen.has(key)) {
      seen.add(key);
      list.push(cleaned);
    }
  }
  return list;
}

function populateLetterSelect(selected = "S:") {
  const sel = $("fLetter");
  sel.innerHTML = LETTERS.map(
    (l) => `<option value="${l}" ${l === selected ? "selected" : ""}>${l} (本地固定磁盘)</option>`
  ).join("");
  if (!LETTERS.includes(selected)) {
    const opt = document.createElement("option");
    opt.value = selected;
    opt.textContent = `${selected} (本地固定磁盘)`;
    opt.selected = true;
    sel.prepend(opt);
  }
}

function renderState() {
  if (!appState) return;
  const { config, statuses, winfsp_ready, winfsp_error } = appState;

  const badge = $("kernelBadge");
  const alertBox = $("winfspAlert");
  if (winfsp_ready) {
    badge.textContent = "🟢 WinFsp 内核引擎就绪";
    badge.className = "kernel-pill ok";
    alertBox.classList.add("hidden");
  } else {
    badge.textContent = "🔴 WinFsp 未就绪";
    badge.className = "kernel-pill err";
    $("winfspAlertText").textContent = winfsp_error || "新电脑尚未安装 WinFsp 驱动";
    alertBox.classList.remove("hidden");
  }

  $("chkAutoStart").checked = !!config.settings.auto_start_windows;
  $("chkTray").checked = !!config.settings.minimize_to_tray;

  const mountedCount = statuses.filter((s) => s.mounted).length;
  const onlineCount = statuses.filter((s) => s.mounted && s.online).length;
  const totalRead = statuses.reduce((a, s) => a + (s.bytes_read || 0), 0);
  const totalWrite = statuses.reduce((a, s) => a + (s.bytes_written || 0), 0);

  $("statMounted").textContent = `${mountedCount} / ${statuses.length}`;
  $("statOnline").textContent = `${onlineCount} 台`;
  $("statTraffic").textContent = `${formatBytes(totalRead)} / ${formatBytes(totalWrite)}`;

  const list = $("driveList");
  list.innerHTML = "";
  for (const s of statuses) {
    const cfg = config.drives.find((d) => d.id === s.id) || {};
    const used = s.total_bytes > s.free_bytes ? s.total_bytes - s.free_bytes : 0;
    const pct = s.total_bytes > 0 ? Math.min(100, Math.round((used / s.total_bytes) * 100)) : 0;
    const shareCount = (s.share_names || []).length;

    let badgeClass = "unmounted";
    let statusClass = "status-idle";
    let statusText = "⚪ 未挂载";
    if (s.mounted && s.online) {
      badgeClass = "";
      statusClass = "status-online";
      statusText = `🟢 已挂载 · 在线 (${s.latency_ms || 1}ms)`;
    } else if (s.mounted && !s.online) {
      badgeClass = "offline";
      statusClass = "status-reconnecting";
      statusText = "🟡 盘符锁定 · 自动重连中";
    }

    const modeBadge =
      shareCount > 1 ? `<span class="mode-tag">聚合 ${shareCount} 个共享</span>` : "";

    const card = document.createElement("div");
    card.className = "drive-card";
    card.innerHTML = `
      <div class="drive-top">
        <div class="drive-ident">
          <div class="letter-badge ${badgeClass}">${s.drive_letter}</div>
          <div>
            <div class="drive-name">${escapeHtml(s.name)} ${modeBadge}</div>
            <div class="drive-unc">${escapeHtml(s.unc_root || "\\\\" + s.ip + "\\(未填共享名)")}</div>
          </div>
        </div>
        <span class="status-pill ${statusClass}">${statusText}</span>
      </div>

      <div class="space-bar-wrap">
        <div class="space-meta">
          <span>${s.mounted && s.total_bytes > 0 ? `已用 ${formatBytes(used)} / 总计 ${formatBytes(s.total_bytes)}` : "等待挂载读取容量"}</span>
          <span>读 ${formatBytes(s.bytes_read)} · 写 ${formatBytes(s.bytes_written)}</span>
        </div>
        <div class="progress-track">
          <div class="progress-fill" style="width: ${s.mounted ? pct : 0}%"></div>
        </div>
      </div>

      ${s.last_error ? `<div class="error-line">⚠️ ${escapeHtml(s.last_error)}</div>` : ""}
      ${shareCount > 1 ? `<div class="hint-text">盘符根目录只列出共享。复制文件或新建文件夹前，请先打开一个共享目录。</div>` : ""}

      <div class="drive-actions">
        <button class="btn btn-primary" data-act="open" data-id="${s.id}" ${s.mounted ? "" : "disabled"}>📂 打开 ${s.drive_letter}</button>
        ${
          s.mounted
            ? `<button class="btn" data-act="unmount" data-id="${s.id}">⏏️ 卸载</button>
               <button class="btn" data-act="reconnect" data-id="${s.id}">🔄 重连</button>`
            : `<button class="btn btn-secondary" data-act="mount" data-id="${s.id}">⚡ 挂载磁盘</button>`
        }
        <button class="btn" data-act="edit" data-id="${s.id}">✏️ 改IP / 选文件夹</button>
        <button class="btn btn-danger" data-act="delete" data-id="${s.id}">🗑️</button>
      </div>
    `;

    card.querySelectorAll("button[data-act]").forEach((btn) => {
      btn.addEventListener("click", () => handleDriveAction(btn.dataset.act, s, cfg));
    });
    list.appendChild(card);
  }
}

function escapeHtml(str) {
  return String(str ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

async function handleDriveAction(act, status, cfg) {
  try {
    if (act === "open") {
      await invoke("open_drive_in_explorer", { driveLetter: status.drive_letter });
    } else if (act === "mount") {
      await invoke("mount_drive", { id: status.id });
      showToast(`已成功挂载 ${status.drive_letter}！`);
      await refreshAll();
    } else if (act === "unmount") {
      await invoke("unmount_drive", { id: status.id });
      showToast(`已卸载 ${status.drive_letter}`);
      await refreshAll();
    } else if (act === "reconnect") {
      await invoke("reconnect_drive", { id: status.id });
      showToast(`已刷新 ${status.drive_letter} 连接`);
      await refreshAll();
    } else if (act === "edit") {
      openModal(cfg);
    } else if (act === "delete") {
      appState = await invoke("delete_drive", { id: status.id });
      showToast(`已移除 ${status.name}`);
      renderState();
    }
  } catch (err) {
    showToast(`操作失败：${err}`);
  }
}

function renderShareChips() {
  const box = $("discoveredBox");
  const toolbar = $("discoveredToolbar");
  if (!discoveredSharesCache.length) {
    toolbar.classList.add("hidden");
    return;
  }

  const selected = parseShareInput($("fShare").value).map((s) => s.toLowerCase());
  toolbar.classList.remove("hidden");
  $("discoveredCount").textContent = `已选 ${selected.length} / 发现 ${discoveredSharesCache.length} 个共享（点击可多选）`;

  box.innerHTML = "";
  for (const sh of discoveredSharesCache) {
    const isSel = selected.includes(sh.name.toLowerCase());
    const chip = document.createElement("button");
    chip.type = "button";
    chip.className = `share-chip ${isSel ? "selected" : ""}`;
    chip.textContent = `${isSel ? "✓ " : ""}${sh.remark ? `${sh.name} (${sh.remark})` : sh.name}`;
    chip.addEventListener("click", () => {
      const cur = parseShareInput($("fShare").value);
      const idx = cur.findIndex((x) => x.toLowerCase() === sh.name.toLowerCase());
      if (idx >= 0) {
        cur.splice(idx, 1);
      } else {
        cur.push(sh.name);
      }
      $("fShare").value = cur.join(", ");
      renderShareChips();
    });
    box.appendChild(chip);
  }
}

function openModal(drive = null) {
  const isNew = !drive;
  discoveredSharesCache = [];
  $("modalTitle").textContent = isNew ? "新增虚拟本地盘" : `编辑配置 · ${drive.name}`;
  $("fId").value = isNew ? "" : drive.id;
  $("fName").value = isNew ? "" : drive.name;
  populateLetterSelect(isNew ? "Y:" : drive.drive_letter);
  $("fIp").value = isNew ? "192.168.1." : drive.ip;
  $("fPort").value = isNew ? 445 : drive.port || 445;
  $("fUser").value = isNew ? "" : drive.username || "";
  $("fPass").value = isNew ? "" : drive.password || "";
  const shareList = isNew
    ? []
    : (drive.share_names && drive.share_names.length ? drive.share_names : parseShareInput(drive.share_name));
  $("fShare").value = shareList.join(", ");
  $("fAutoMount").checked = isNew ? true : !!drive.auto_mount;
  $("probeHint").textContent = "";
  $("discoveredToolbar").classList.add("hidden");
  $("discoveredBox").classList.add("hidden");
  $("discoveredBox").innerHTML = "";
  $("modalBackdrop").classList.remove("hidden");
}

function closeModal() {
  $("modalBackdrop").classList.add("hidden");
}

async function refreshAll() {
  appState = await invoke("get_app_state");
  renderState();
}

async function refreshStatusesOnly() {
  if (!appState) return;
  try {
    appState.statuses = await invoke("get_statuses");
    renderState();
  } catch (_) {}
}

window.addEventListener("DOMContentLoaded", async () => {
  const appWin = getCurrentWindow();
  $("btnMin").addEventListener("click", () => appWin.minimize());
  $("btnClose").addEventListener("click", () => appWin.close());
  $("btnAddDrive").addEventListener("click", () => openModal(null));
  $("btnCloseModal").addEventListener("click", closeModal);
  $("btnCancelModal").addEventListener("click", closeModal);

  $("chkAutoStart").addEventListener("change", saveSettingsFromUi);
  $("chkTray").addEventListener("change", saveSettingsFromUi);
  $("fShare").addEventListener("input", renderShareChips);

  $("btnInstallWinfsp").addEventListener("click", async () => {
    const btn = $("btnInstallWinfsp");
    btn.disabled = true;
    btn.textContent = "正在调用 winget 安装...";
    try {
      const msg = await invoke("install_winfsp_driver");
      showToast(msg);
    } catch (err) {
      showToast(`${err}`);
    } finally {
      btn.disabled = false;
      btn.textContent = "⚡ 一键安装 WinFsp 驱动";
    }
  });

  $("btnPingIp").addEventListener("click", async () => {
    const ip = $("fIp").value.trim();
    const port = Number($("fPort").value) || 445;
    $("probeHint").textContent = `正在探测 ${ip}:${port}...`;
    const ms = await invoke("test_tcp_probe", { ip, port });
    $("probeHint").textContent =
      ms != null ? `✅ 连通成功！延迟 ${ms} ms` : `❌ 无法连上 ${ip}:${port}，请检查 IP 或防火墙`;
  });

  $("btnSelectAllShares").addEventListener("click", () => {
    $("fShare").value = discoveredSharesCache.map((s) => s.name).join(", ");
    renderShareChips();
  });

  $("btnClearShares").addEventListener("click", () => {
    $("fShare").value = "";
    renderShareChips();
  });

  $("btnDiscoverShares").addEventListener("click", async () => {
    const ip = $("fIp").value.trim();
    const username = $("fUser").value.trim();
    const password = $("fPass").value;
    const box = $("discoveredBox");
    box.classList.remove("hidden");
    $("discoveredToolbar").classList.add("hidden");
    box.innerHTML = `<span class="hint-text">正在枚举 \\\\${escapeHtml(ip)} 的共享目录...</span>`;
    try {
      const shares = await invoke("discover_shares_cmd", { ip, username, password });
      discoveredSharesCache = shares;
      if (!shares.length) {
        box.innerHTML = `<span class="hint-text">未发现可见共享，请确认账号权限或手动输入共享名。</span>`;
        return;
      }
      renderShareChips();
    } catch (err) {
      discoveredSharesCache = [];
      box.innerHTML = `<span class="hint-text" style="color:#fca5a5;">${escapeHtml(err)}</span>`;
    }
  });

  $("driveForm").addEventListener("submit", async (e) => {
    e.preventDefault();
    const shareList = parseShareInput($("fShare").value);
    if (!shareList.length) {
      showToast("请至少填写或勾选 1 个共享文件夹！");
      return;
    }
    const drive = {
      id: $("fId").value,
      name: $("fName").value.trim(),
      drive_letter: $("fLetter").value,
      ip: $("fIp").value.trim(),
      port: Number($("fPort").value) || 445,
      share_name: shareList.join(", "),
      share_names: shareList,
      username: $("fUser").value.trim(),
      password: $("fPass").value,
      enabled: true,
      auto_mount: $("fAutoMount").checked,
    };
    try {
      appState = await invoke("upsert_drive", { drive });
      closeModal();
      showToast(`已保存并应用 ${drive.name} (${drive.drive_letter})！`);
      renderState();
    } catch (err) {
      showToast(`保存失败：${err}`);
    }
  });

  await refreshAll();
  setInterval(refreshStatusesOnly, 2500);
});

async function saveSettingsFromUi() {
  try {
    const cfg = await invoke("save_settings", {
      autoStartWindows: $("chkAutoStart").checked,
      minimizeToTray: $("chkTray").checked,
    });
    if (appState) appState.config = cfg;
    showToast("设置已保存");
  } catch (err) {
    showToast(`设置保存失败：${err}`);
  }
}
