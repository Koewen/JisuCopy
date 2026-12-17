const { getCurrentWindow } = window.__TAURI__.window;
const { listen, emit } = window.__TAURI__.event;
const { invoke } = window.__TAURI__.core;

const appWindow = getCurrentWindow();

// 当前设置中的主题（system/light/dark），用于响应系统主题变化
let currentTheme = 'system';

function applyTheme(theme) {
  currentTheme = theme || 'system';
  const prefersLight = window.matchMedia('(prefers-color-scheme: light)').matches;
  const light = currentTheme === 'light' || (currentTheme === 'system' && prefersLight);
  document.documentElement.dataset.theme = light ? 'light' : 'dark';
  // 纯色兜底或未收到玻璃亮度时，按主题给出初始文字色
  if (!document.documentElement.dataset.inkSet) {
    document.documentElement.dataset.ink = light ? 'dark' : 'light';
  }
  requestAnimationFrame(() => redrawSpeedGraph());
}

function applySettings(settings) {
  if (!settings) return;
  applyTheme(settings.theme);
  const g = settings.glass || {};
  if (typeof g.radius === 'number') {
    document.documentElement.style.setProperty('--radius', `${g.radius}px`);
  }
  if (settings.auto_ink === false) {
    const light = document.documentElement.dataset.theme === 'light';
    document.documentElement.dataset.ink = light ? 'dark' : 'light';
    delete document.documentElement.dataset.inkSet;
  }
  if (settings.render_mode === 'solid') {
    document.documentElement.dataset.glass = 'solid';
  }
}

// 玻璃背后的平均亮度驱动文字明暗：data-ink 供 CSS 覆盖 token，同时重绘速度曲线
function applyInk(ink) {
  document.documentElement.dataset.inkSet = '1';
  if (document.documentElement.dataset.ink !== ink) {
    document.documentElement.dataset.ink = ink;
    requestAnimationFrame(() => redrawSpeedGraph());
  }
}

// 速度曲线历史数据：每项为 { percent, speed }
let speedHistory = [];
let lastGraphUpdateTime = 0;
let currentPercent = 0;
let isDelete = false;
let hideTimer = null;
let lastSpeed = 0;

// 获取当前主题下的 CSS 变量值（用于画布按主题重绘）
function cssVar(name, fallback) {
  const value = getComputedStyle(document.documentElement).getPropertyValue(name);
  return (value && value.trim()) || fallback;
}

// HTML 转义，防止注入
function escapeHtml(str) {
  if (typeof str !== 'string') return '';
  return str
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

// 取路径中的文件名
function getBasename(path) {
  if (!path) return '';
  const normalized = path.replace(/\\/g, '/');
  return normalized.split('/').pop() || path;
}

// 格式化剩余时间
function formatTime(seconds) {
  if (seconds < 60) return `${Math.round(seconds)} 秒`;
  const minutes = Math.floor(seconds / 60);
  const secs = Math.round(seconds % 60);
  return `${minutes} 分 ${secs} 秒`;
}

// 取消按钮
const cancelBtn = document.getElementById('cancel-btn');
if (cancelBtn) {
  cancelBtn.addEventListener('click', async () => {
    try {
      await emit('copy-cancel');
    } catch (e) {
      console.error(e);
    }
  });
}

const prepCancelBtn = document.getElementById('prep-cancel-btn');
if (prepCancelBtn) {
  prepCancelBtn.addEventListener('click', async () => {
    try {
      await emit('copy-cancel');
    } catch (e) {
      console.error(e);
    }
  });
}

// 齿轮按钮：打开设置窗口
const openSettingsBtn = document.getElementById('open-settings-btn');
if (openSettingsBtn) {
  openSettingsBtn.addEventListener('click', async () => {
    try {
      await invoke('open_settings');
    } catch (e) {
      console.error(e);
    }
  });
}

document.getElementById('error-close-btn').addEventListener('click', async () => {
  document.getElementById('error-overlay').style.display = 'none';
  try {
    await appWindow.hide();
  } catch (e) {
    console.error(e);
  }
});

// 格式化文件大小
function formatBytes(bytes) {
  if (bytes >= 1073741824) return `${(bytes / 1073741824).toFixed(2)} GB`;
  if (bytes >= 1048576) return `${(bytes / 1048576).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} 字节`;
}

// 将 Unix 毫秒时间戳格式化为“YYYY-MM-DD HH:mm”
function formatDate(ms) {
  if (!ms) return '未知时间';
  const d = new Date(ms);
  const pad = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

// ========== 同名文件冲突提示 ==========
let conflictItems = [];
let conflictIndex = 0;
let conflictActions = [];

// 渲染当前待决定的冲突文件
function showConflictItem() {
  const item = conflictItems[conflictIndex];
  if (!item) return;
  document.getElementById('conflict-counter').innerText = `${conflictIndex + 1} / ${conflictItems.length}`;
  const nameEl = document.getElementById('conflict-name');
  nameEl.innerText = item.name;
  nameEl.title = item.name;
  document.getElementById('conflict-src').innerText = `源：${formatBytes(item.src_size)} · ${formatDate(item.src_time)}`;
  document.getElementById('conflict-dest').innerText = `目标：${formatBytes(item.dest_size)} · ${formatDate(item.dest_time)}`;
  const badge = document.getElementById('conflict-badge');
  if (item.dest_time > item.src_time) {
    badge.innerText = '目标较新';
    badge.style.display = 'inline-block';
  } else if (item.src_time > item.dest_time) {
    badge.innerText = '源较新';
    badge.style.display = 'inline-block';
  } else {
    badge.style.display = 'none';
  }
}

// 提交全部冲突决定给后台
function submitConflictActions() {
  document.getElementById('conflict-overlay').style.display = 'none';
  const actions = conflictActions.slice();
  try {
    emit('conflict-decision', { actions });
  } catch (e) {
    console.error(e);
  }
}

// 处理一次按钮点击
function onConflictChoose(action) {
  if (conflictIndex >= conflictItems.length) return;
  const applyAll = document.getElementById('conflict-apply-all').checked;
  if (applyAll) {
    // 为剩余所有冲突应用同一操作
    while (conflictActions.length < conflictItems.length) {
      conflictActions.push(action);
    }
    conflictIndex = conflictItems.length;
    submitConflictActions();
  } else {
    conflictActions.push(action);
    conflictIndex += 1;
    if (conflictIndex < conflictItems.length) {
      showConflictItem();
    } else {
      submitConflictActions();
    }
  }
}

document.getElementById('conflict-overwrite-btn').addEventListener('click', () => onConflictChoose('overwrite'));
document.getElementById('conflict-skip-btn').addEventListener('click', () => onConflictChoose('skip'));
document.getElementById('conflict-keep-btn').addEventListener('click', () => onConflictChoose('keepboth'));

// 接收后台的冲突询问
listen('conflict-ask', (event) => {
  const payload = event.payload || {};
  conflictItems = payload.items || [];
  conflictIndex = 0;
  conflictActions = [];
  if (conflictItems.length === 0) return;
  // 默认勾选“为所有冲突执行此操作”，与系统对话框一致
  document.getElementById('conflict-apply-all').checked = true;
  showConflictItem();
  document.getElementById('conflict-overlay').style.display = 'flex';
});

// 按设备像素比调整画布实际像素尺寸，避免高分屏下发虚
function resizeCanvas() {
  const canvas = document.getElementById('speed-canvas');
  if (!canvas) return;
  const rect = canvas.getBoundingClientRect();
  const dpr = window.devicePixelRatio || 1;
  const width = Math.max(1, Math.round(rect.width * dpr));
  const height = Math.max(1, Math.round(rect.height * dpr));
  if (canvas.width !== width || canvas.height !== height) {
    canvas.width = width;
    canvas.height = height;
  }
  const ctx = canvas.getContext('2d');
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
}

// 仅按当前历史数据重绘曲线（不新增数据点）
function redrawSpeedGraph() {
  const canvas = document.getElementById('speed-canvas');
  if (!canvas) return;
  const ctx = canvas.getContext('2d');
  const dpr = window.devicePixelRatio || 1;
  const w = canvas.width / dpr;
  const h = canvas.height / dpr;

  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);

  // 网格线
  ctx.strokeStyle = cssVar('--graph-grid', 'rgba(255,255,255,0.07)');
  ctx.lineWidth = 1;
  for (let i = 1; i < 3; i++) {
    const y = Math.round((h / 3) * i) + 0.5;
    ctx.beginPath();
    ctx.moveTo(0, y);
    ctx.lineTo(w, y);
    ctx.stroke();
  }

  if (speedHistory.length < 2) return;

  const maxSpeed = Math.max(...speedHistory.map((p) => p.speed), 50.0);
  const xOf = (percent) => w * (percent / 100);
  const yOf = (speed) => h - (speed / maxSpeed) * (h - 4) - 2;

  // 曲线下方的渐变填充
  const gradient = ctx.createLinearGradient(0, 0, 0, h);
  gradient.addColorStop(0, cssVar('--graph-fill-top', 'rgba(56,189,248,0.32)'));
  gradient.addColorStop(1, cssVar('--graph-fill-bottom', 'rgba(56,189,248,0.02)'));

  ctx.beginPath();
  ctx.moveTo(0, h);
  for (let i = 0; i < speedHistory.length; i++) {
    const p = speedHistory[i];
    ctx.lineTo(xOf(p.percent), yOf(p.speed));
  }
  ctx.lineTo(xOf(currentPercent), h);
  ctx.closePath();
  ctx.fillStyle = gradient;
  ctx.fill();

  // 曲线
  ctx.beginPath();
  for (let i = 0; i < speedHistory.length; i++) {
    const p = speedHistory[i];
    const x = xOf(p.percent);
    const y = yOf(p.speed);
    if (i === 0) ctx.moveTo(x, y);
    else ctx.lineTo(x, y);
  }
  ctx.strokeStyle = cssVar('--graph-line', '#38bdf8');
  ctx.lineWidth = 1.5;
  ctx.lineJoin = 'round';
  ctx.stroke();
}

// 新增一个速度采样点并重绘
function drawSpeedGraph(percent, speed) {
  if (speedHistory.length === 0 && percent > 0) {
    speedHistory.push({ percent: 0, speed: speed });
  }
  speedHistory.push({ percent: percent, speed: speed });
  currentPercent = percent;
  lastSpeed = speed;
  resizeCanvas();
  redrawSpeedGraph();
}

// 窗口尺寸或主题变化时重设画布并按最后一次数据重绘
window.addEventListener('resize', () => {
  resizeCanvas();
  redrawSpeedGraph();
});
const lightMedia = window.matchMedia('(prefers-color-scheme: light)');
if (lightMedia.addEventListener) {
  lightMedia.addEventListener('change', () => {
    // 仅在“跟随系统”时响应系统切换
    if (currentTheme === 'system') {
      applyTheme('system');
    }
  });
}

// 复制/删除开始事件
listen('copy-start', (event) => {
  const { sources, destination, description, concurrency, total_files, total_bytes } = event.payload;

  // 没有目标路径说明是删除操作
  isDelete = !destination;

  // 显示准备视图，隐藏主进度视图
  document.getElementById('preparing-view').style.display = 'flex';
  document.getElementById('dashboard').style.display = 'none';

  const labelSpeed = document.getElementById('label-speed');
  const preparingText = document.getElementById('preparing-text');

  if (preparingText) {
    preparingText.innerText = '正在索引文件……';
  }
  const preparingCount = document.getElementById('preparing-count');
  if (preparingCount) {
    preparingCount.innerText = '已索引 0 个文件';
  }

  if (isDelete) {
    if (labelSpeed) labelSpeed.innerText = '删除速度';
    document.getElementById('stat-speed').innerText = '0 文件/秒';
    document.getElementById('progress-bytes').innerText = `0 / ${total_files.toLocaleString()} 个文件`;
    document.getElementById('stat-files').innerText = `0 / ${total_files.toLocaleString()}`;
  } else {
    if (labelSpeed) labelSpeed.innerText = '速度';
    document.getElementById('stat-speed').innerText = '0.0 MB/s';
    const totalMb = (total_bytes / 1048576).toFixed(1);
    document.getElementById('progress-bytes').innerText = `0.0 MB / ${totalMb} MB`;
    document.getElementById('stat-files').innerText = `0 / ${total_files.toLocaleString()}`;
  }

  // 重置曲线与画布
  speedHistory = [];
  currentPercent = 0;
  lastGraphUpdateTime = 0;
  lastSpeed = 0;
  const canvas = document.getElementById('speed-canvas');
  if (canvas) {
    resizeCanvas();
    redrawSpeedGraph();
  }

  // 显示调度策略说明
  const strategyLine = document.getElementById('strategy-line');
  if (strategyLine) {
    const desc = description || '';
    strategyLine.innerText = desc ? `调度策略：${desc}` : '调度策略：—';
    strategyLine.title = desc;
  }

  document.getElementById('stat-eta').innerText = '计算中……';
  document.getElementById('progress-percent').innerText = '0%';
  document.getElementById('status-msg').innerText = '初始化……';
  document.getElementById('cancel-btn').style.display = 'inline-block';

  // 取消上一轮任务遗留的自动隐藏计时
  if (hideTimer) {
    clearTimeout(hideTimer);
    hideTimer = null;
  }
  const fill = document.getElementById('progress-fill');
  if (fill) fill.style.width = '0%';
  const curFile = document.getElementById('current-file');
  if (curFile) {
    curFile.innerText = '—';
    curFile.title = '';
  }

  // 更新活动任务行（默认隐藏区域）
  const jobsList = document.getElementById('jobs-list');
  if (jobsList) {
    jobsList.innerHTML = '';
    sources.forEach((src) => {
      const item = document.createElement('div');
      item.className = 'job-item';
      if (isDelete) {
        item.innerHTML = `<span title="${escapeHtml(src)}">删除：${escapeHtml(getBasename(src))}</span>`;
      } else {
        item.innerHTML = `<span title="${escapeHtml(src)}">${escapeHtml(getBasename(src))}</span> → <span title="${escapeHtml(destination)}">${escapeHtml(getBasename(destination))}</span>`;
      }
      jobsList.appendChild(item);
    });
  }

  document.getElementById('error-overlay').style.display = 'none';
  // 重置上一轮遗留的冲突提示
  conflictItems = [];
  conflictIndex = 0;
  conflictActions = [];
  document.getElementById('conflict-overlay').style.display = 'none';
});

// 进度更新事件
listen('copy-progress', (event) => {
  const { files_completed, bytes_completed, speed_mbps, eta_seconds, total_files, total_bytes, current_file } = event.payload;

  // 隐藏准备视图，显示主进度视图
  document.getElementById('preparing-view').style.display = 'none';
  document.getElementById('dashboard').style.display = 'flex';

  document.getElementById('stat-files').innerText = `${files_completed.toLocaleString()} / ${total_files.toLocaleString()}`;

  const isCountBased = isDelete || total_bytes === 0;

  if (isCountBased) {
    document.getElementById('stat-speed').innerText = `${Math.round(speed_mbps).toLocaleString()} 文件/秒`;
  } else {
    document.getElementById('stat-speed').innerText = `${speed_mbps.toFixed(1)} MB/s`;
  }

  if (eta_seconds < 0) {
    document.getElementById('stat-eta').innerText = '计算中……';
  } else if (eta_seconds === 0) {
    document.getElementById('stat-eta').innerText = '完成';
  } else {
    document.getElementById('stat-eta').innerText = formatTime(eta_seconds);
  }

  const percent = total_bytes > 0
    ? Math.round((bytes_completed / total_bytes) * 100)
    : (total_files > 0 ? Math.round((files_completed / total_files) * 100) : 0);
  document.getElementById('progress-percent').innerText = `${percent}%`;

  const fill = document.getElementById('progress-fill');
  if (fill) fill.style.width = `${percent}%`;

  const curEl = document.getElementById('current-file');
  if (curEl && current_file) {
    curEl.innerText = getBasename(current_file);
    curEl.title = current_file;
  }

  if (isCountBased) {
    document.getElementById('progress-bytes').innerText = `${files_completed.toLocaleString()} / ${total_files.toLocaleString()} 个文件`;
    document.getElementById('status-msg').innerText = isDelete ? '删除中……' : '复制中……';
  } else {
    const bytesMb = (bytes_completed / 1048576).toFixed(1);
    const totalMb = (total_bytes / 1048576).toFixed(1);
    document.getElementById('progress-bytes').innerText = `${bytesMb} MB / ${totalMb} MB`;
    document.getElementById('status-msg').innerText = '复制中……';
  }

  const now = Date.now();
  if (now - lastGraphUpdateTime >= 250 || speedHistory.length === 0 || percent === 100) {
    drawSpeedGraph(percent, speed_mbps);
    lastGraphUpdateTime = now;
  }
});

// 任务完成事件
listen('copy-complete', (event) => {
  const { files_copied, bytes_copied, failures, was_cancelled, skipped } = event.payload;

  document.getElementById('preparing-view').style.display = 'none';
  document.getElementById('dashboard').style.display = 'flex';
  document.getElementById('conflict-overlay').style.display = 'none';
  const skippedCount = skipped || 0;

  if (failures && failures.length > 0) {
    const errorList = document.getElementById('error-list');
    errorList.innerHTML = '';
    failures.forEach(([path, err]) => {
      const p = document.createElement('div');
      p.style.marginBottom = '6px';
      p.innerHTML = `<span style="color: var(--error-title); font-weight: 600;">${escapeHtml(getBasename(path))}</span>：${escapeHtml(err)}`;
      errorList.appendChild(p);
    });
    document.getElementById('error-overlay').style.display = 'flex';
    document.getElementById('status-msg').innerText = `失败（${failures.length}）`;
  } else if (was_cancelled) {
    document.getElementById('status-msg').innerText = '已取消';
    document.getElementById('cancel-btn').style.display = 'none';
    hideTimer = setTimeout(async () => {
      hideTimer = null;
      try {
        await appWindow.hide();
      } catch (e) {
        console.error(e);
      }
    }, 1500);
  } else {
    document.getElementById('status-msg').innerText = skippedCount > 0 ? `完成（跳过 ${skippedCount} 个）` : '完成';
    document.getElementById('cancel-btn').style.display = 'none';
    document.getElementById('progress-percent').innerText = '100%';
    const fill = document.getElementById('progress-fill');
    if (fill) fill.style.width = '100%';
    hideTimer = setTimeout(async () => {
      hideTimer = null;
      try {
        await appWindow.hide();
      } catch (e) {
        console.error(e);
      }
    }, 1500);
  }
});

// 索引进度事件
listen('indexing-progress', (event) => {
  const count = event.payload;
  const preparingCount = document.getElementById('preparing-count');
  if (preparingCount) {
    preparingCount.innerText = `已索引 ${Number(count).toLocaleString()} 个文件`;
  }
});

// 启动时先按当前尺寸初始化画布
resizeCanvas();
redrawSpeedGraph();

// ========== 设置与玻璃状态初始化 ==========
// 主动查询玻璃层状态，避免首帧事件早于监听注册而丢失
async function syncMainGlassState() {
  try {
    const gs = await invoke('get_glass_state', { label: 'main' });
    if (gs.ready) document.documentElement.dataset.glass = 'native';
    else if (gs.fallback) document.documentElement.dataset.glass = 'solid';
    if (gs.ink && settingsAutoInk) applyInk(gs.ink);
  } catch (e) { /* 忽略 */ }
}
let settingsAutoInk = true;
window.addEventListener('focus', syncMainGlassState);
listen('settings-changed', (event) => {
  applySettings(event.payload);
  if (event.payload) settingsAutoInk = event.payload.auto_ink !== false;
});
listen('glass-ink', (event) => applyInk(event.payload));
listen('glass-ready', () => {
  document.documentElement.dataset.glass = 'native';
  requestAnimationFrame(() => redrawSpeedGraph());
});
listen('glass-fallback', () => {
  document.documentElement.dataset.glass = 'solid';
  requestAnimationFrame(() => redrawSpeedGraph());
});
(async () => {
  try {
    const settings = await invoke('get_settings');
    settingsAutoInk = settings.auto_ink !== false;
    applySettings(settings);
    if (settings && settings.render_mode === 'solid') {
      document.documentElement.dataset.glass = 'solid';
    }
    await syncMainGlassState();
  } catch (e) {
    const prefersLight = window.matchMedia('(prefers-color-scheme: light)').matches;
    document.documentElement.dataset.theme = prefersLight ? 'light' : 'dark';
    document.documentElement.dataset.ink = prefersLight ? 'dark' : 'light';
    document.documentElement.dataset.glass = 'solid';
  }
})();