const { getCurrentWindow } = window.__TAURI__.window;
const { listen, emit } = window.__TAURI__.event;
const { invoke } = window.__TAURI__.core;

const appWindow = getCurrentWindow();

// ========== 主题与玻璃状态 ==========
// 已移除设置面板：主题始终跟随系统，文字明暗由玻璃层按背后壁纸亮度自动切换。
function isSystemLight() {
  return !!(window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches);
}

function applyInk(ink) {
  if (!ink) return;
  if (document.documentElement.dataset.ink !== ink) {
    document.documentElement.dataset.ink = ink;
    requestAnimationFrame(redrawSpeedGraph);
  }
}

function applySystemTheme() {
  const light = isSystemLight();
  document.documentElement.dataset.theme = light ? 'light' : 'dark';
  // 纯色兜底（无原生玻璃）时文字色跟随主题；原生玻璃时由亮度事件驱动
  if (document.documentElement.dataset.glass !== 'native') {
    applyInk(light ? 'dark' : 'light');
  }
  requestAnimationFrame(redrawSpeedGraph);
}

// 主动查询玻璃层状态，避免首帧事件早于监听注册而丢失
async function syncMainGlassState() {
  try {
    const gs = await invoke('get_glass_state', { label: 'main' });
    if (gs.ready) document.documentElement.dataset.glass = 'native';
    else if (gs.fallback) document.documentElement.dataset.glass = 'solid';
    if (gs.ready && gs.ink) applyInk(gs.ink);
  } catch (e) { /* 忽略 */ }
}

// ========== 状态变量 ==========
let speedSamples = []; // 速度采样：{ t: 毫秒时间戳, speed: MB/s }
let currentPercent = 0;
let isDelete = false;
let hideTimer = null;
let taskStartTime = 0;
let taskTotalFiles = 0;
let taskTotalBytes = 0;
let hovering = false;
let graphDirty = false;
let graphRaf = 0;

// 速度曲线时间窗口（毫秒）
const GRAPH_WINDOW_MS = 60000;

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
  if (!isFinite(seconds) || seconds < 0) return '计算中…';
  if (seconds < 1) return '不到 1 秒';
  if (seconds < 60) return `${Math.round(seconds)} 秒`;
  const minutes = Math.floor(seconds / 60);
  const secs = Math.round(seconds % 60);
  if (minutes < 60) return `${minutes} 分 ${secs} 秒`;
  const hours = Math.floor(minutes / 60);
  return `${hours} 小时 ${minutes % 60} 分`;
}

// 格式化耗时
function formatDuration(seconds) {
  if (!isFinite(seconds) || seconds < 0) return '0 秒';
  if (seconds < 60) return `${seconds.toFixed(seconds < 10 ? 1 : 0)} 秒`;
  const minutes = Math.floor(seconds / 60);
  const secs = Math.round(seconds % 60);
  return `${minutes} 分 ${secs} 秒`;
}

// 格式化文件大小
function formatBytes(bytes) {
  if (bytes >= 1073741824) return `${(bytes / 1073741824).toFixed(2)} GB`;
  if (bytes >= 1048576) return `${(bytes / 1048576).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

// 格式化传输速度（MB/s，超过 1024 MB/s 时显示 GB/s）
function formatSpeed(mbps) {
  if (!isFinite(mbps) || mbps < 0) return '0.0 MB/s';
  if (mbps >= 1024) return `${(mbps / 1024).toFixed(2)} GB/s`;
  return `${mbps.toFixed(1)} MB/s`;
}

// 将 Unix 毫秒时间戳格式化为“YYYY-MM-DD HH:mm”
function formatDate(ms) {
  if (!ms) return '未知时间';
  const d = new Date(ms);
  const pad = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

// 任务结束后自动隐藏窗口；鼠标悬停在窗口上时暂停计时，移开后继续
function scheduleHide(delayMs) {
  if (hideTimer) clearTimeout(hideTimer);
  const tryHide = async () => {
    if (hovering) {
      hideTimer = setTimeout(tryHide, 500);
      return;
    }
    hideTimer = null;
    try {
      await appWindow.hide();
    } catch (e) {
      console.error(e);
    }
  };
  hideTimer = setTimeout(tryHide, delayMs);
}

window.addEventListener('mouseenter', () => { hovering = true; });
window.addEventListener('mouseleave', () => { hovering = false; });

// 取消按钮
const cancelBtn = document.getElementById('cancel-btn');
if (cancelBtn) {
  cancelBtn.addEventListener('click', async () => {
    cancelBtn.disabled = true;
    cancelBtn.innerText = '取消中…';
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
    prepCancelBtn.disabled = true;
    prepCancelBtn.innerText = '取消中…';
    try {
      await emit('copy-cancel');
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
  document.getElementById('conflict-apply-all').checked = true;
  showConflictItem();
  document.getElementById('conflict-overlay').style.display = 'flex';
});

// ========== 速度曲线（时间轴滚动窗口） ==========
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

// 按当前采样重绘曲线（不新增数据点）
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

  const now = Date.now();
  const cutoff = now - GRAPH_WINDOW_MS;
  // 丢弃滑出时间窗口的旧采样
  while (speedSamples.length > 0 && speedSamples[0].t < cutoff) {
    speedSamples.shift();
  }
  if (speedSamples.length < 2) return;

  let maxSpeed = 50.0;
  for (const p of speedSamples) {
    if (p.speed > maxSpeed) maxSpeed = p.speed;
  }
  maxSpeed *= 1.12; // 顶部留白，避免曲线贴顶

  const xOf = (t) => w - ((now - t) / GRAPH_WINDOW_MS) * w;
  const yOf = (speed) => h - (speed / maxSpeed) * (h - 4) - 2;

  // 曲线下方的渐变填充
  const gradient = ctx.createLinearGradient(0, 0, 0, h);
  gradient.addColorStop(0, cssVar('--graph-fill-top', 'rgba(56,189,248,0.32)'));
  gradient.addColorStop(1, cssVar('--graph-fill-bottom', 'rgba(56,189,248,0.02)'));

  ctx.beginPath();
  ctx.moveTo(xOf(speedSamples[0].t), h);
  for (const p of speedSamples) {
    ctx.lineTo(xOf(p.t), yOf(p.speed));
  }
  ctx.lineTo(xOf(speedSamples[speedSamples.length - 1].t), h);
  ctx.closePath();
  ctx.fillStyle = gradient;
  ctx.fill();

  // 曲线
  ctx.beginPath();
  for (let i = 0; i < speedSamples.length; i++) {
    const p = speedSamples[i];
    const x = xOf(p.t);
    const y = yOf(p.speed);
    if (i === 0) ctx.moveTo(x, y);
    else ctx.lineTo(x, y);
  }
  ctx.strokeStyle = cssVar('--graph-line', '#38bdf8');
  ctx.lineWidth = 1.5;
  ctx.lineJoin = 'round';
  ctx.stroke();

  // 末端采样点的小圆点，突出当前速度
  const last = speedSamples[speedSamples.length - 1];
  ctx.beginPath();
  ctx.arc(xOf(last.t), yOf(last.speed), 2, 0, Math.PI * 2);
  ctx.fillStyle = cssVar('--graph-line', '#38bdf8');
  ctx.fill();
}

// 合并同一帧内的多次重绘请求
function requestGraphDraw() {
  if (graphRaf) return;
  graphRaf = requestAnimationFrame(() => {
    graphRaf = 0;
    resizeCanvas();
    redrawSpeedGraph();
  });
}

// 新增一个速度采样并请求重绘
function pushSpeedSample(speed) {
  const now = Date.now();
  speedSamples.push({ t: now, speed });
  requestGraphDraw();
}

// 窗口尺寸或主题变化时重设画布并按最后一次数据重绘
window.addEventListener('resize', () => {
  resizeCanvas();
  redrawSpeedGraph();
});
const lightMedia = window.matchMedia('(prefers-color-scheme: light)');
if (lightMedia.addEventListener) {
  lightMedia.addEventListener('change', () => {
    applySystemTheme();
  });
}

function setStatus(text, cls) {
  const el = document.getElementById('status-msg');
  if (!el) return;
  el.innerText = text;
  el.classList.remove('done', 'warn');
  if (cls) el.classList.add(cls);
}

// 复制/删除开始事件
listen('copy-start', (event) => {
  const { sources, destination, description, concurrency, total_files, total_bytes } = event.payload;

  // 没有目标路径说明是删除操作
  isDelete = !destination;
  taskStartTime = Date.now();
  taskTotalFiles = total_files || 0;
  taskTotalBytes = total_bytes || 0;

  // 恢复取消按钮状态
  const cBtn = document.getElementById('cancel-btn');
  if (cBtn) {
    cBtn.style.display = 'inline-block';
    cBtn.disabled = false;
    cBtn.innerText = '取消';
  }
  const pBtn = document.getElementById('prep-cancel-btn');
  if (pBtn) {
    pBtn.disabled = false;
    pBtn.innerText = '取消';
  }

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
    document.getElementById('progress-bytes').innerText = `0 / ${(total_files || 0).toLocaleString()} 个文件`;
    document.getElementById('stat-files').innerText = `0 / ${(total_files || 0).toLocaleString()}`;
  } else {
    if (labelSpeed) labelSpeed.innerText = '速度';
    document.getElementById('stat-speed').innerText = '0.0 MB/s';
    document.getElementById('progress-bytes').innerText = `0 B / ${formatBytes(total_bytes || 0)}`;
    document.getElementById('stat-files').innerText = `0 / ${(total_files || 0).toLocaleString()}`;
  }

  // 重置速度曲线
  speedSamples = [];
  currentPercent = 0;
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

  document.getElementById('stat-eta').innerText = '计算中…';
  document.getElementById('progress-percent').innerText = '0%';
  setStatus('准备中…');
  document.getElementById('progress-fill').style.width = '0%';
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
    document.getElementById('stat-speed').innerText = formatSpeed(speed_mbps);
  }

  if (isCountBased) {
    document.getElementById('stat-eta').innerText = eta_seconds < 0
      ? '计算中…'
      : (eta_seconds < 0.5 ? '即将完成' : formatTime(eta_seconds));
  } else if (eta_seconds < 0) {
    document.getElementById('stat-eta').innerText = '计算中…';
  } else if (eta_seconds < 0.5) {
    document.getElementById('stat-eta').innerText = '即将完成';
  } else {
    document.getElementById('stat-eta').innerText = formatTime(eta_seconds);
  }

  const percent = total_bytes > 0
    ? Math.min(100, Math.max(0, (bytes_completed / total_bytes) * 100))
    : (total_files > 0 ? Math.min(100, (files_completed / total_files) * 100) : 0);
  currentPercent = percent;
  document.getElementById('progress-percent').innerText = `${Math.floor(percent)}%`;

  const fill = document.getElementById('progress-fill');
  if (fill) fill.style.width = `${percent.toFixed(1)}%`;

  const curEl = document.getElementById('current-file');
  if (curEl && current_file) {
    const base = getBasename(current_file);
    if (curEl.innerText !== base) curEl.innerText = base;
    curEl.title = current_file;
  }

  if (isCountBased) {
    document.getElementById('progress-bytes').innerText = `${files_completed.toLocaleString()} / ${total_files.toLocaleString()} 个文件`;
    setStatus(isDelete ? '删除中…' : '复制中…');
  } else {
    document.getElementById('progress-bytes').innerText = `${formatBytes(bytes_completed)} / ${formatBytes(total_bytes)}`;
    setStatus('复制中…');
  }

  pushSpeedSample(speed_mbps);
});

// 任务完成事件
listen('copy-complete', (event) => {
  const { files_copied, bytes_copied, failures, was_cancelled, skipped } = event.payload;

  document.getElementById('preparing-view').style.display = 'none';
  document.getElementById('dashboard').style.display = 'flex';
  document.getElementById('conflict-overlay').style.display = 'none';
  if (hideTimer) {
    clearTimeout(hideTimer);
    hideTimer = null;
  }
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
    setStatus(`失败（${failures.length}）`, 'warn');
  } else if (was_cancelled) {
    setStatus('已取消');
    document.getElementById('cancel-btn').style.display = 'none';
    scheduleHide(1200);
  } else {
    const elapsed = Math.max(0.001, (Date.now() - taskStartTime) / 1000);
    setStatus(skippedCount > 0 ? `完成（跳过 ${skippedCount} 个）` : '完成', 'done');
    document.getElementById('cancel-btn').style.display = 'none';
    document.getElementById('progress-percent').innerText = '100%';
    const fill = document.getElementById('progress-fill');
    if (fill) fill.style.width = '100%';
    document.getElementById('stat-files').innerText = `${files_copied.toLocaleString()} / ${files_copied.toLocaleString()}`;
    document.getElementById('stat-eta').innerText = '0 秒';
    if (isDelete) {
      document.getElementById('progress-bytes').innerText = `共删除 ${files_copied.toLocaleString()} 个文件 · 用时 ${formatDuration(elapsed)}`;
    } else {
      const avgSpeed = bytes_copied / elapsed / 1048576;
      document.getElementById('progress-bytes').innerText = `${formatBytes(bytes_copied)} · 用时 ${formatDuration(elapsed)} · 平均 ${formatSpeed(avgSpeed)}`;
      document.getElementById('progress-fill').style.width = '100%';
    }
    document.getElementById('current-file').innerText = '—';
    document.getElementById('current-file').title = '';
    document.getElementById('stat-speed').innerText = '0.0 MB/s';
    if (fill) fill.style.width = '100%';
    scheduleHide(2200);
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

// 启动时初始化画布与主题
resizeCanvas();
redrawSpeedGraph();
window.addEventListener('focus', syncMainGlassState);
listen('glass-ink', (event) => applyInk(event.payload));
listen('glass-ready', () => {
  document.documentElement.dataset.glass = 'native';
  requestAnimationFrame(redrawSpeedGraph);
});
listen('glass-fallback', () => {
  document.documentElement.dataset.glass = 'solid';
  requestAnimationFrame(redrawSpeedGraph);
});
applySystemTheme();
syncMainGlassState();