const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

let settings = null;
let uiPhase = 'idle';
let micListBusy = false;

function fmtTime(ms) {
  const s = Math.floor(ms / 1000);
  const p = (n) => String(n).padStart(2, '0');
  return `${p(Math.floor(s / 3600))}:${p(Math.floor((s % 3600) / 60))}:${p(s % 60)}`;
}
function fmtSize(b) {
  if (b >= 1073741824) return (b / 1073741824).toFixed(2) + ' GB';
  if (b >= 1048576) return (b / 1048576).toFixed(1) + ' MB';
  return Math.max(1, Math.round(b / 1024)) + ' KB';
}
let toastTimer = null;
function toast(kind, msg) {
  const t = $('toast');
  t.textContent = msg;
  t.className = 'toast ' + kind;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { t.className = 'toast hidden'; }, kind === 'error' ? 14000 : 5000);
}
async function run(cmd, args) {
  try { return await invoke(cmd, args); }
  catch (e) { toast('error', String(e)); return null; }
}

// ---------- settings
function applySettingsToInputs() {
  $('quality').value = settings.quality;
  $('encoder').value = settings.encoder;
  $('show_cursor').checked = settings.show_cursor;
  $('record_system').checked = settings.record_system;
  $('record_mic').checked = settings.record_mic;
  $('output_dir').value = settings.output_dir;
  $('mic_gain').value = Math.round(settings.mic_gain * 100);
  $('system_gain').value = Math.round(settings.system_gain * 100);
  $('mic_gain_v').textContent = $('mic_gain').value + '%';
  $('system_gain_v').textContent = $('system_gain').value + '%';
}
function readInputs() {
  return {
    ...settings,
    quality: $('quality').value,
    encoder: $('encoder').value,
    show_cursor: $('show_cursor').checked,
    record_system: $('record_system').checked,
    record_mic: $('record_mic').checked,
    mic_device: $('mic_device').value,
    mic_gain: Number($('mic_gain').value) / 100,
    system_gain: Number($('system_gain').value) / 100,
  };
}
async function saveSettings() {
  settings = readInputs();
  await run('save_settings', { settings });
}

async function refreshMics() {
  if (micListBusy) return;
  micListBusy = true;
  const list = (await run('list_mics')) || [];
  const sel = $('mic_device');
  const current = settings ? settings.mic_device : sel.value;
  sel.innerHTML = '';
  const add = (value, label) => {
    const o = document.createElement('option');
    o.value = value; o.textContent = label; sel.appendChild(o);
  };
  add('', 'Windows default microphone');
  list.forEach((n) => add(n, n));
  if (current && !list.includes(current)) add(current, current + ' (not connected)');
  sel.value = current;
  micListBusy = false;
}

// ---------- status
const MIC_TEXT = {
  capturing: ['green', 'Mic audio is being captured'],
  waiting: ['amber', 'Mic starting'],
  silent: ['amber', 'Mic connected, no sound detected'],
  stalled: ['red', 'Mic stopped sending audio'],
  disconnected: ['red', 'Mic not connected'],
};
const SYS_TEXT = {
  playing: ['green', 'System audio is being captured'],
  idle: ['gray', 'Ready, nothing playing'],
  disconnected: ['red', 'No output device'],
};
function setPill(el, [color, text]) { el.className = 'pill ' + color; el.textContent = text; }

function onStatus(s) {
  const busy = s.phase === 'busy';
  if (!busy) uiPhase = s.phase;
  document.body.className = uiPhase;
  if (s.elapsed_ms != null) $('timer').textContent = fmtTime(s.elapsed_ms);

  const rec = $('btn-rec'), pause = $('btn-pause');
  if (uiPhase === 'idle') {
    rec.textContent = 'Start recording'; rec.className = 'big start';
    pause.textContent = 'Pause';
  } else {
    rec.textContent = 'Stop and save'; rec.className = 'big stop';
    pause.textContent = uiPhase === 'paused' ? 'Resume' : 'Pause';
  }
  rec.disabled = busy || (uiPhase === 'idle' && s.ffmpeg_ok === false && s.qsv !== null);
  pause.disabled = busy || uiPhase === 'idle';
  $('btn-shot').disabled = busy;

  $('state-label').textContent = busy ? s.busy_label
    : uiPhase === 'recording' ? 'Recording (' + (s.encoder || 'encoding') + ')'
    : uiPhase === 'paused' ? 'Paused'
    : 'Ready to record';

  ['quality', 'encoder', 'show_cursor', 'btn-folder'].forEach((id) => { $(id).disabled = uiPhase !== 'idle' || busy; });

  // encoder chip
  const chip = $('chip-enc');
  if (s.qsv === null) { chip.textContent = 'Encoder: checking'; chip.className = 'chip'; }
  else if (!s.ffmpeg_ok) { chip.textContent = 'FFmpeg missing'; chip.className = 'chip bad'; }
  else if (s.qsv) { chip.textContent = 'Intel Quick Sync available'; chip.className = 'chip ok'; }
  else { chip.textContent = 'Quick Sync unavailable, using CPU'; chip.className = 'chip warn'; }
  const key = $('chip-key');
  key.textContent = s.shortcut_ok ? 'Shortcut Ctrl+Alt+F9' : 'Ctrl+Alt+F9 is used by another app';
  key.className = s.shortcut_ok ? 'chip' : 'chip bad';

  // audio
  const a = s.audio;
  const recSys = $('record_system').checked, recMic = $('record_mic').checked;
  $('sys-bar').style.width = (a.sys_level * 100).toFixed(0) + '%';
  $('mic-bar').style.width = (a.mic_level * 100).toFixed(0) + '%';
  $('mic-bar').parentElement.classList.toggle('hot', a.mic_level > 0.92);
  $('sys-bar').parentElement.classList.toggle('hot', a.sys_level > 0.92);
  setPill($('sys-pill'), recSys ? (SYS_TEXT[a.sys_status] || ['gray', a.sys_status]) : ['gray', 'Not recorded']);
  setPill($('mic-pill'), recMic ? (MIC_TEXT[a.mic_status] || ['gray', a.mic_status]) : ['gray', 'Not recorded']);
  $('sys-dev').textContent = a.sys_device ? 'Output: ' + a.sys_device : '';
  $('mic-detail').textContent = (a.mic_device ? a.mic_device + ': ' : '') + a.mic_detail;
}

// ---------- history
async function refreshHistory() {
  const items = (await run('list_recordings')) || [];
  const box = $('hist');
  box.innerHTML = '';
  if (!items.length) {
    const d = document.createElement('div');
    d.className = 'empty';
    d.textContent = 'Nothing saved yet. Press Start recording or Ctrl+Alt+F9.';
    box.appendChild(d);
    return;
  }
  for (const it of items) {
    const row = document.createElement('div'); row.className = 'item';
    const name = document.createElement('div'); name.className = 'name'; name.textContent = it.name; name.title = it.path;
    const meta = document.createElement('div'); meta.className = 'meta';
    meta.textContent = fmtSize(it.size) + '  ' + new Date(it.modified * 1000).toLocaleString();
    const acts = document.createElement('div'); acts.className = 'acts';
    const mk = (label, fn) => { const b = document.createElement('button'); b.textContent = label; b.onclick = fn; acts.appendChild(b); };
    mk(it.kind === 'video' ? 'Play' : 'Open', () => run('open_path', { path: it.path }));
    mk('Show in folder', () => run('show_in_folder', { path: it.path }));
    mk('Delete', async () => {
      if (!confirm('Delete ' + it.name + '? This cannot be undone.')) return;
      await run('delete_recording', { path: it.path });
      refreshHistory();
    });
    row.append(name, meta, acts);
    box.appendChild(row);
  }
}

// ---------- wiring
$('btn-rec').onclick = async () => {
  if (uiPhase === 'idle') {
    await saveSettings();
    await run('start_recording');
  } else {
    const p = await run('stop_recording');
    if (p) toast('ok', 'Saved: ' + p);
    refreshHistory();
  }
};
$('btn-pause').onclick = async () => {
  await run(uiPhase === 'paused' ? 'resume_recording' : 'pause_recording');
};
$('btn-shot').onclick = async () => {
  const p = await run('take_screenshot');
  if (p) { toast('ok', 'Screenshot saved: ' + p); refreshHistory(); }
};
$('btn-folder').onclick = async () => {
  const p = await run('choose_folder');
  if (p) { $('output_dir').value = p; settings.output_dir = p; await saveSettings(); refreshHistory(); }
};
$('btn-open-folder').onclick = () => run('open_folder');
$('btn-refresh').onclick = refreshHistory;
$('btn-mics').onclick = refreshMics;
['quality', 'encoder', 'show_cursor', 'record_system', 'record_mic', 'mic_device'].forEach((id) => {
  $(id).addEventListener('change', saveSettings);
});
['mic_gain', 'system_gain'].forEach((id) => {
  $(id).addEventListener('input', () => { $(id + '_v').textContent = $(id).value + '%'; });
  $(id).addEventListener('change', saveSettings);
});

listen('status', (e) => onStatus(e.payload));
listen('toast', (e) => toast(e.payload.kind, e.payload.msg));
listen('history-changed', refreshHistory);

(async function init() {
  settings = await run('get_settings');
  if (settings) applySettingsToInputs();
  await refreshMics();
  await refreshHistory();
  // pick up wireless microphones that connect later
  setInterval(() => {
    if (!document.hidden && document.activeElement !== $('mic_device')) refreshMics();
  }, 6000);
})();
