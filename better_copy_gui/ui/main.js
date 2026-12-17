const { getCurrentWindow } = window.__TAURI__.window;
const { listen, emit } = window.__TAURI__.event;

const appWindow = getCurrentWindow();

// State for Speed Graph and Thread Animator
let speedHistory = []; // Will store { percent: number, speed: number }
let copyActive = false;
let threadInterval = null;
let animationFrameId = null;
let lastGraphUpdateTime = 0;
let currentPercent = 0;
let isDelete = false;
let hideTimer = null;

// HTML escaping helper to prevent XSS
function escapeHtml(str) {
  if (typeof str !== 'string') return '';
  return str
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

// Helper to get file basename
function getBasename(path) {
  if (!path) return '';
  const normalized = path.replace(/\\/g, '/');
  return normalized.split('/').pop() || path;
}

// Helper to format remaining time
function formatTime(seconds) {
  if (seconds < 60) return `${Math.round(seconds)}s`;
  const minutes = Math.floor(seconds / 60);
  const secs = Math.round(seconds % 60);
  return `${minutes}m ${secs}s`;
}

// Window control bindings
const closeBtn = document.getElementById('close-btn');
if (closeBtn) {
  closeBtn.addEventListener('click', async () => {
    try {
      await emit('copy-cancel');
    } catch (e) {
      console.error(e);
    }
    try {
      await appWindow.hide();
    } catch (e) {
      console.error(e);
    }
  });
}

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

document.getElementById('error-close-btn').addEventListener('click', async () => {
  document.getElementById('error-overlay').style.display = 'none';
  try {
    await appWindow.hide();
  } catch (e) {
    console.error(e);
  }
});

// Thread Visualization Animator
function startThreadAnimation(concurrency) {
  stopThreadAnimation();
  
  const threadGrid = document.getElementById('thread-grid');
  if (threadGrid) {
    threadGrid.innerHTML = '';
    for (let i = 0; i < concurrency; i++) {
      const dot = document.createElement('div');
      dot.className = 'thread-dot';
      threadGrid.appendChild(dot);
    }
  }

  copyActive = true;
  let startTime = Date.now();

  function animate() {
    if (!copyActive) return;
    const dots = document.querySelectorAll('.thread-dot');
    if (dots && dots.length > 0) {
      const elapsed = (Date.now() - startTime) / 1000;
      dots.forEach((dot, index) => {
        // Compute a smooth wave phase
        const wave = Math.sin(elapsed * 5 + index * 0.5);
        // Map wave (-1 to 1) to opacity/brightness (0.2 to 1.0)
        const opacity = 0.2 + (wave + 1) * 0.4;
        dot.style.opacity = opacity;
        if (opacity > 0.5) {
          dot.classList.add('active');
        } else {
          dot.classList.remove('active');
        }
      });
    }
    animationFrameId = requestAnimationFrame(animate);
  }

  animate();
}

function stopThreadAnimation() {
  copyActive = false;
  if (animationFrameId) {
    cancelAnimationFrame(animationFrameId);
    animationFrameId = null;
  }
  if (threadInterval) {
    clearInterval(threadInterval);
    threadInterval = null;
  }
  const dots = document.querySelectorAll('.thread-dot');
  dots.forEach((dot) => {
    dot.classList.remove('active');
    dot.style.opacity = '0.15';
  });
}

// SVG/Canvas Speed Graph Drawer (Acts as the progress bar)
function drawSpeedGraph(percent, speed) {
  const canvas = document.getElementById('speed-canvas');
  if (!canvas) return;
  const ctx = canvas.getContext('2d');
  
  // Start with 0% data point if history is empty
  if (speedHistory.length === 0 && percent > 0) {
    speedHistory.push({ percent: 0, speed: speed });
  }
  
  speedHistory.push({ percent: percent, speed: speed });
  currentPercent = percent;
  
  ctx.clearRect(0, 0, canvas.width, canvas.height);
  
  // Draw grid lines
  ctx.strokeStyle = 'rgba(255, 255, 255, 0.03)';
  ctx.lineWidth = 1;
  for (let i = 1; i < 3; i++) {
    const y = (canvas.height / 3) * i;
    ctx.beginPath();
    ctx.moveTo(0, y);
    ctx.lineTo(canvas.width, y);
    ctx.stroke();
  }
  
  if (speedHistory.length < 2) return;
  
  const maxSpeed = Math.max(...speedHistory.map(h => h.speed), 50.0); // Baseline scale of 50 MB/s
  
  // Draw gradient area under the line
  const gradient = ctx.createLinearGradient(0, 0, 0, canvas.height);
  gradient.addColorStop(0, 'rgba(16, 185, 129, 0.18)');
  gradient.addColorStop(1, 'rgba(16, 185, 129, 0.0)');
  
  ctx.beginPath();
  ctx.moveTo(0, canvas.height);
  
  for (let i = 0; i < speedHistory.length; i++) {
    const x = canvas.width * (speedHistory[i].percent / 100);
    const y = canvas.height - (speedHistory[i].speed / maxSpeed) * (canvas.height - 4) - 2;
    ctx.lineTo(x, y);
  }
  const lastX = canvas.width * (currentPercent / 100);
  ctx.lineTo(lastX, canvas.height);
  ctx.closePath();
  ctx.fillStyle = gradient;
  ctx.fill();
  
  // Draw line
  ctx.beginPath();
  for (let i = 0; i < speedHistory.length; i++) {
    const x = canvas.width * (speedHistory[i].percent / 100);
    const y = canvas.height - (speedHistory[i].speed / maxSpeed) * (canvas.height - 4) - 2;
    if (i === 0) {
      ctx.moveTo(x, y);
    } else {
      ctx.lineTo(x, y);
    }
  }
  ctx.strokeStyle = '#34d399'; // Bright Emerald
  ctx.lineWidth = 1.5;
  ctx.stroke();
}

// Event listeners for copy progress updates
listen('copy-start', (event) => {
  const { sources, destination, description, concurrency, total_files, total_bytes } = event.payload;
  
  // Detect if this is a delete operation (no destination path)
  isDelete = !destination;
  
  // Show preparing loader, hide main dashboard
  document.getElementById('preparing-view').style.display = 'flex';
  document.getElementById('dashboard').style.display = 'none';
  
  const labelSpeed = document.getElementById('label-speed');
  const preparingText = document.getElementById('preparing-text');
  
  if (preparingText) {
    preparingText.innerText = "Indexing files to speed up operation";
  }
  const preparingCount = document.getElementById('preparing-count');
  if (preparingCount) {
    preparingCount.innerText = "0 files indexed";
  }

  if (isDelete) {
    if (labelSpeed) labelSpeed.innerText = "Delete Rate";
    document.getElementById('stat-speed').innerText = '0 files/s';
    document.getElementById('progress-bytes').innerText = `0 / ${total_files.toLocaleString()} files`;
    document.getElementById('stat-files').innerText = `0 / ${total_files.toLocaleString()}`;
  } else {
    if (labelSpeed) labelSpeed.innerText = "Speed";
    document.getElementById('stat-speed').innerText = '0.0 MB/s';
    const total_mb = (total_bytes / 1048576).toFixed(1);
    document.getElementById('progress-bytes').innerText = `0.0 MB / ${total_mb} MB`;
    document.getElementById('stat-files').innerText = `0 / ${total_files.toLocaleString()}`;
  }
  
  // Reset graph history and clear canvas
  speedHistory = [];
  currentPercent = 0;
  lastGraphUpdateTime = 0;
  const canvas = document.getElementById('speed-canvas');
  if (canvas) {
    const ctx = canvas.getContext('2d');
    ctx.clearRect(0, 0, canvas.width, canvas.height);
  }
  
  const profileDesc = document.getElementById('profile-desc');
  if (profileDesc) {
    profileDesc.innerText = description || (isDelete ? "Deleting files..." : "Copying files...");
  }
  const profileConcurrency = document.getElementById('profile-concurrency');
  if (profileConcurrency) {
    profileConcurrency.innerText = `${concurrency} threads`;
  }
  document.getElementById('stat-eta').innerText = 'Calculating...';
  document.getElementById('progress-percent').innerText = '0%';
  document.getElementById('status-msg').innerText = 'Initializing...';
  document.getElementById('cancel-btn').style.display = 'inline-block';

  // Cancel a pending auto-hide from a previous job, reset progress bar & current file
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
  
  // Update active transfer rows
  const jobsList = document.getElementById('jobs-list');
  jobsList.innerHTML = '';
  
  sources.forEach((src) => {
    const item = document.createElement('div');
    item.className = 'job-item';
    if (isDelete) {
      item.innerHTML = `
        <span style="font-weight: 500; color: #f87171; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; max-width: 440px;" title="${escapeHtml(src)}">🗑️ Delete: ${escapeHtml(getBasename(src))}</span>
      `;
    } else {
      item.innerHTML = `
        <span style="font-weight: 500; color: #f3f4f6; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; max-width: 220px;" title="${escapeHtml(src)}">${escapeHtml(getBasename(src))}</span>
        <span style="color: #6b7280; margin: 0 8px;">➔</span>
        <span style="color: #9ca3af; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; max-width: 220px;" title="${escapeHtml(destination)}">${escapeHtml(getBasename(destination))}</span>
      `;
    }
    jobsList.appendChild(item);
  });
  
  startThreadAnimation(concurrency);
  document.getElementById('error-overlay').style.display = 'none';
});

listen('copy-progress', (event) => {
  const { files_completed, bytes_completed, speed_mbps, eta_seconds, total_files, total_bytes, current_file } = event.payload;
  
  // Hide preparing loader, show main dashboard
  document.getElementById('preparing-view').style.display = 'none';
  document.getElementById('dashboard').style.display = 'flex';
  
  document.getElementById('stat-files').innerText = `${files_completed.toLocaleString()} / ${total_files.toLocaleString()}`;
  
  const isCountBased = isDelete || total_bytes === 0;
  
  if (isCountBased) {
    document.getElementById('stat-speed').innerText = `${Math.round(speed_mbps).toLocaleString()} files/s`;
  } else {
    document.getElementById('stat-speed').innerText = `${speed_mbps.toFixed(1)} MB/s`;
  }
  
  if (eta_seconds < 0) {
    document.getElementById('stat-eta').innerText = 'Calculating...';
  } else if (eta_seconds === 0) {
    document.getElementById('stat-eta').innerText = 'Done';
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
    document.getElementById('progress-bytes').innerText = `${files_completed.toLocaleString()} / ${total_files.toLocaleString()} files`;
    document.getElementById('status-msg').innerText = isDelete ? 'Deleting...' : 'Copying...';
  } else {
    const bytes_mb = (bytes_completed / 1048576).toFixed(1);
    const total_mb = (total_bytes / 1048576).toFixed(1);
    document.getElementById('progress-bytes').innerText = `${bytes_mb} MB / ${total_mb} MB`;
    document.getElementById('status-msg').innerText = 'Copying...';
  }
  
  const now = Date.now();
  if (now - lastGraphUpdateTime >= 250 || speedHistory.length === 0 || percent === 100) {
    drawSpeedGraph(percent, speed_mbps);
    lastGraphUpdateTime = now;
  }
});

listen('copy-complete', (event) => {
  const { files_copied, bytes_copied, failures, was_cancelled } = event.payload;
  
  // Ensure main dashboard/overlay is shown on completion
  document.getElementById('preparing-view').style.display = 'none';
  document.getElementById('dashboard').style.display = 'flex';
  
  stopThreadAnimation();
  
  if (failures && failures.length > 0) {
    const errorList = document.getElementById('error-list');
    errorList.innerHTML = '';
    failures.forEach(([path, err]) => {
      const p = document.createElement('div');
      p.style.marginBottom = '6px';
      p.innerHTML = `<span style="color: #ef4444; font-weight: 500;">${escapeHtml(getBasename(path))}</span>: ${escapeHtml(err)}`;
      errorList.appendChild(p);
    });
    document.getElementById('error-overlay').style.display = 'flex';
    document.getElementById('status-msg').innerText = `Failed (${failures.length})`;
  } else if (was_cancelled) {
    document.getElementById('status-msg').innerText = 'Cancelled';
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
    document.getElementById('status-msg').innerText = 'Done';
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

listen('indexing-progress', (event) => {
  const count = event.payload;
  const preparingCount = document.getElementById('preparing-count');
  if (preparingCount) {
    preparingCount.innerText = `${count.toLocaleString()} files indexed`;
  }
});
