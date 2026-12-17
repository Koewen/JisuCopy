// BetterCopy 设置页脚本：实时读写玻璃参数、主题与窗口选项
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const { getCurrentWindow } = window.__TAURI__.window;

const appWindow = getCurrentWindow();

const PRESETS = {
  liquid: {
    preset: 'liquid', clarity: 0.90, blur: 0.50, refract: 30, edge: 24,
    dispersion: 0.30, highlight: 0.80, shadow: 0.30, tint: '#FFFFFF', radius: 12,
  },
  frosted: {
    preset: 'frosted', clarity: 0.75, blur: 1.00, refract: 6, edge: 10,
    dispersion: 0.04, highlight: 0.45, shadow: 0.30, tint: '#F5F5FA', radius: 12,
  },
};

let settings = {
  glass: { ...PRESETS.liquid },
  theme: 'system',
  auto_ink: true,
  render_mode: 'auto',
};

const PAGE_TITLES = {
  material: '材质',
  appearance: '外观',
  window: '窗口',
  about: '关于',
};

// ========== 主题与文字颜色 ==========
function resolveLight(theme) {
  if (theme === 'light') return true;
  if (theme === 'dark') return false;
  return window.matchMedia('(prefers-color-scheme: light)').matches;
}

function applyTheme(theme) {
  const light = resolveLight(theme || 'system');
  document.documentElement.dataset.theme = light ? 'light' : 'dark';
  if (!settings.auto_ink) {
    delete document.documentElement.dataset.inkSet;
    document.documentElement.dataset.ink = light ? 'dark' : 'light';
  }
}

function applyRadius(radius) {
  if (typeof radius === 'number') {
    document.documentElement.style.setProperty('--radius', `${radius}px`);
  }
}

// ========== 控件渲染 ==========
const sliderDefs = [
  { key: 'clarity', fmt: (v) => `${Math.round(v * 100)}%` },
  { key: 'blur', fmt: (v) => `${Math.round(v * 100)}%` },
  { key: 'refract', fmt: (v) => `${Math.round(v)} px` },
  { key: 'edge', fmt: (v) => `${Math.round(v)} px` },
  { key: 'dispersion', fmt: (v) => Number(v).toFixed(2) },
  { key: 'highlight', fmt: (v) => `${Math.round(v * 100)}%` },
  { key: 'shadow', fmt: (v) => `${Math.round(v * 100)}%` },
  { key: 'radius', fmt: (v) => `${Math.round(v)} px` },
];

function renderSliders() {
  for (const def of sliderDefs) {
    const input = document.getElementById(def.key);
    const out = document.getElementById(`${def.key}-val`);
    if (!input) continue;
    const value = Number(settings.glass[def.key]);
    input.value = String(value);
    if (out) out.innerText = def.fmt(value);
  }
}

function renderPreset() {
  document.querySelectorAll('.preset-card').forEach((card) => {
    card.classList.toggle('active', card.dataset.preset === settings.glass.preset);
  });
}

function renderSwatches() {
  const tint = (settings.glass.tint || '#FFFFFF').toUpperCase();
  document.querySelectorAll('.swatch[data-color]').forEach((sw) => {
    sw.classList.toggle('active', sw.dataset.color.toUpperCase() === tint);
  });
  const custom = document.getElementById('tint-custom');
  if (custom) custom.value = /^#[0-9A-F]{6}$/i.test(tint) ? tint : '#FFFFFF';
}

function renderSegmented(id, value) {
  const el = document.getElementById(id);
  if (!el) return;
  el.querySelectorAll('button').forEach((btn) => {
    btn.classList.toggle('active', btn.dataset.value === value);
  });
}

function render() {
  applyTheme(settings.theme);
  applyRadius(settings.glass.radius);
  renderSliders();
  renderPreset();
  renderSwatches();
  renderSegmented('theme-seg', settings.theme);
  renderSegmented('render-seg', settings.render_mode);
  const autoInk = document.getElementById('auto-ink');
  if (autoInk) autoInk.checked = !!settings.auto_ink;
}

// ========== 写回设置 ==========
let saveTimer = null;
let pendingPatch = null;

function queuePatch(patch) {
  pendingPatch = pendingPatch ? merge(pendingPatch, patch) : patch;
  if (saveTimer) return;
  saveTimer = setTimeout(async () => {
    const p = pendingPatch;
    pendingPatch = null;
    saveTimer = null;
    if (!p) return;
    try {
      const next = await invoke('update_settings', { patch: p });
      settings = next;
      applyTheme(settings.theme);
      applyRadius(settings.glass.radius);
      renderPreset();
      renderSwatches();
    } catch (e) {
      console.error(e);
    }
  }, 40);
}

function merge(a, b) {
  const out = { ...a };
  for (const k of Object.keys(b)) {
    if (b[k] && typeof b[k] === 'object' && !Array.isArray(b[k])) {
      out[k] = merge(a[k] || {}, b[k]);
    } else {
      out[k] = b[k];
    }
  }
  return out;
}

async function saveNow(patch) {
  try {
    settings = await invoke('update_settings', { patch });
    render();
  } catch (e) {
    console.error(e);
  }
}

// ========== 事件绑定 ==========
// 导航切换
document.querySelectorAll('.nav-item').forEach((btn) => {
  btn.addEventListener('click', () => {
    const page = btn.dataset.page;
    document.querySelectorAll('.nav-item').forEach((b) => b.classList.toggle('active', b === btn));
    document.querySelectorAll('.page').forEach((p) => p.classList.toggle('active', p.id === `page-${page}`));
    const title = document.getElementById('page-title');
    if (title) title.innerText = PAGE_TITLES[page] || '';
  });
});

// 关闭
document.getElementById('close-btn').addEventListener('click', () => {
  invoke('close_settings').catch((e) => console.error(e));
});

// 滑块：实时预览，标记为自定义
for (const def of sliderDefs) {
  const input = document.getElementById(def.key);
  const out = document.getElementById(`${def.key}-val`);
  if (!input) continue;
  input.addEventListener('input', () => {
    const value = Number(input.value);
    if (out) out.innerText = def.fmt(value);
    settings.glass[def.key] = value;
    settings.glass.preset = 'custom';
    renderPreset();
    if (def.key === 'radius') applyRadius(value);
    queuePatch({ glass: { [def.key]: value, preset: 'custom' } });
  });
}

// 预设
document.querySelectorAll('.preset-card').forEach((card) => {
  card.addEventListener('click', () => {
    const preset = PRESETS[card.dataset.preset];
    if (!preset) return;
    settings.glass = { ...preset };
    renderSliders();
    renderPreset();
    renderSwatches();
    applyRadius(preset.radius);
    saveNow({ glass: { ...preset } });
  });
});

// 色调色块
document.querySelectorAll('.swatch[data-color]').forEach((sw) => {
  sw.addEventListener('click', () => {
    const color = sw.dataset.color;
    settings.glass.tint = color;
    settings.glass.preset = 'custom';
    renderSwatches();
    renderPreset();
    queuePatch({ glass: { tint: color, preset: 'custom' } });
  });
});

const tintCustom = document.getElementById('tint-custom');
if (tintCustom) {
  tintCustom.addEventListener('input', () => {
    const color = tintCustom.value.toUpperCase();
    settings.glass.tint = color;
    settings.glass.preset = 'custom';
    renderPreset();
    document.querySelectorAll('.swatch[data-color]').forEach((sw) => sw.classList.remove('active'));
    queuePatch({ glass: { tint: color, preset: 'custom' } });
  });
}

// 主题分段
const themeSeg = document.getElementById('theme-seg');
if (themeSeg) {
  themeSeg.querySelectorAll('button').forEach((btn) => {
    btn.addEventListener('click', () => {
      settings.theme = btn.dataset.value;
      render();
      saveNow({ theme: settings.theme });
    });
  });
}

// 渲染模式分段
const renderSeg = document.getElementById('render-seg');
if (renderSeg) {
  renderSeg.querySelectorAll('button').forEach((btn) => {
    btn.addEventListener('click', () => {
      settings.render_mode = btn.dataset.value;
      render();
      saveNow({ render_mode: settings.render_mode });
    });
  });
}

// 自动文字颜色
const autoInk = document.getElementById('auto-ink');
if (autoInk) {
  autoInk.addEventListener('change', () => {
    settings.auto_ink = autoInk.checked;
    if (settings.auto_ink) {
      delete document.documentElement.dataset.inkSet;
      document.documentElement.dataset.ink = resolveLight(settings.theme) ? 'dark' : 'light';
    } else {
      applyTheme(settings.theme);
    }
    saveNow({ auto_ink: settings.auto_ink });
  });
}

// 开机自启
const autostart = document.getElementById('autostart');
if (autostart) {
  autostart.addEventListener('change', async () => {
    try {
      const enabled = await invoke('set_autostart', { enabled: autostart.checked });
      autostart.checked = !!enabled;
    } catch (e) {
      console.error(e);
      autostart.checked = !autostart.checked;
    }
  });
}

// 预览主窗口
const previewBtn = document.getElementById('preview-btn');
if (previewBtn) {
  previewBtn.addEventListener('click', () => {
    invoke('preview_main_window').catch((e) => console.error(e));
  });
}

// 重建桌面快捷方式
const shortcutBtn = document.getElementById('shortcut-btn');
const shortcutHint = document.getElementById('shortcut-hint');
if (shortcutBtn) {
  shortcutBtn.addEventListener('click', async () => {
    shortcutBtn.disabled = true;
    try {
      const desk = await invoke('rebuild_desktop_shortcut');
      if (shortcutHint) shortcutHint.innerText = `已重建桌面快捷方式：${desk}\\BetterCopy 设置.lnk`;
    } catch (e) {
      if (shortcutHint) shortcutHint.innerText = `重建失败：${e}`;
    } finally {
      shortcutBtn.disabled = false;
    }
  });
}

// 恢复默认
document.getElementById('reset-btn').addEventListener('click', async () => {
  try {
    settings = await invoke('reset_settings');
    render();
  } catch (e) {
    console.error(e);
  }
});

// ========== 初始化 ==========
// 主动查询玻璃层状态，避免首帧事件早于监听注册而丢失
async function syncGlassState() {
  try {
    const gs = await invoke('get_glass_state', { label: 'settings' });
    if (gs.ready) document.documentElement.dataset.glass = 'native';
    else if (gs.fallback) document.documentElement.dataset.glass = 'solid';
    if (gs.ink && settings.auto_ink && settings.render_mode !== 'solid') {
      document.documentElement.dataset.inkSet = '1';
      document.documentElement.dataset.ink = gs.ink;
    }
  } catch (e) { /* 忽略 */ }
}

window.addEventListener('focus', syncGlassState);
listen('settings-changed', (event) => {
  if (!event.payload) return;
  settings = event.payload;
  render();
});
listen('glass-ink', (event) => {
  if (!settings.auto_ink) return;
  document.documentElement.dataset.inkSet = '1';
  document.documentElement.dataset.ink = event.payload;
});
listen('glass-ready', () => {
  document.documentElement.dataset.glass = 'native';
});
listen('glass-fallback', () => {
  document.documentElement.dataset.glass = 'solid';
});

(async () => {
  try {
    settings = await invoke('get_settings');
    render();
    if (settings.render_mode === 'solid') {
      document.documentElement.dataset.glass = 'solid';
    }
    const auto = await invoke('get_autostart');
    if (autostart) autostart.checked = !!auto;
  } catch (e) {
    console.error(e);
    document.documentElement.dataset.glass = 'solid';
  }
  await syncGlassState();
  // 首帧竞争兜底：短暂重试几次
  for (const delay of [300, 900, 2000]) {
    setTimeout(() => {
      if (!document.documentElement.dataset.glass) syncGlassState();
    }, delay);
  }
  try {
    if (window.__TAURI__.app && window.__TAURI__.app.getVersion) {
      const ver = await window.__TAURI__.app.getVersion();
      const el = document.getElementById('about-version');
      if (el) el.innerText = ver;
    }
  } catch (e) { /* 忽略版本号读取失败 */ }
})();

// 系统主题变化时，仅“跟随系统”需要更新底色（文字颜色仍可由玻璃亮度接管）
window.matchMedia('(prefers-color-scheme: light)').addEventListener('change', () => {
  if (settings.theme === 'system') applyTheme('system');
});