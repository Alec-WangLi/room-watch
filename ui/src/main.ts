import './style.css';
import { convertFileSrc, invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow, type Window as TauriWindow } from '@tauri-apps/api/window';

// ---------------------------------------------------------------- types

type ViewName = 'overview' | 'people' | 'album' | 'events' | 'settings';

type RecentEvent = {
  id: number;
  ts_ms: number;
  at?: string;
  kind: string;
  label: string;
  name: string | null;
  hits: number;
  prompt: boolean;
};

type EvLike = {
  id: number;
  ts_ms: number;
  kind: string;
  label: string;
  name: string | null;
  hits: number;
  prompt: boolean;
  snapshot_path?: string | null;
  video_path?: string | null;
  video_pending?: boolean;
};

type StatusPayload = {
  online: boolean;
  state: string;
  error?: string;
  paused: boolean;
  heartbeat_fresh?: boolean;
  heartbeat_age_seconds?: number | null;
  stale_after_seconds?: number;
  started_at?: string | null;
  heartbeat_at?: string | null;
  source?: string | null;
  frames?: number | null;
  events_today?: number | null;
  last_event_at?: string | null;
  last_error?: string | null;
  dry_run?: boolean | null;
  recording?: boolean | null;
  note?: string | null;
  desired_running?: boolean;
  recent_events: RecentEvent[];
};

type EventRow = {
  id: number;
  ts_ms: number;
  kind: string;
  label: string;
  name: string | null;
  hits: number;
  prompt: boolean;
  snapshot_path: string | null;
  video_path: string | null;
  video_pending: boolean;
};

type CaptureItem = { time: string; jpg: string; mp4: string | null; mp4_pending: boolean; bytes: number };
type CaptureDay = { date: string; items: CaptureItem[] };

type StrangerRow = {
  cluster_id: number;
  person_id: number;
  hits: number;
  first_seen: number;
  last_seen: number;
  best_face_path: string | null;
};

type VisionSummary = {
  available: boolean;
  stranger_pending: number;
  strangers: StrangerRow[];
  error?: string | null;
};

type AppInfo = {
  root: string;
  config_path: string;
  version: string;
  config_loaded: boolean;
  config_error?: string | null;
  selftest_page?: string | null;
  selftest?: boolean;
};

type PersonCard = {
  person_id: number;
  cluster_id: number;
  kind: string;
  name: string | null;
  hits: number;
  first_seen: number;
  last_seen: number;
  best_face_path: string | null;
  prompted_at: number | null;
  embeddings_count: number;
  recent_embedding_id: number | null;
  templates_count: number;
};

type PeoplePayload = {
  available: boolean;
  error?: string | null;
  owner: { registered: boolean; name: string | null; templates_count: number };
  people: PersonCard[];
};

type MarkResult = {
  ok: boolean;
  action: string;
  person_id: number;
  cluster_id?: number | null;
  new_cluster_id?: number | null;
  new_person_id?: number | null;
  name?: string | null;
  message: string;
  templates_added: number;
  templates_total?: number;
  templates_skipped?: number;
  templates_capped?: boolean;
};

type SettingsData = {
  root: string;
  config_path: string;
  config_loaded: boolean;
  config_error?: string | null;
  version: string;
  notify: {
    channel: string;
    channels: string[];
    wecom_bot: { webhook_masked: string; webhook_set: boolean; send_video: boolean; events: boolean };
    webhook: { url_masked: string; url_set: boolean; events: boolean; digest: boolean };
    wxpusher: {
      app_token_masked: string;
      app_token_set: boolean;
      uid: string;
      events: boolean;
      digest: boolean;
    };
    serverchan: { sendkey_masked: string; sendkey_set: boolean; events: boolean; digest: boolean };
  };
  camera: { index: number; source: string | null };
  snapshot: { keep_days: number };
  storage: { max_total_gb: number };
  record: { pre_roll_seconds: number; max_seconds: number };
  vision: {
    low_light_enabled: boolean;
    threshold_high: number;
    threshold_low: number;
    threshold_cluster: number;
    prompt_after_hits: number;
  };
  voice: { enabled: boolean; text: string; cooldown_seconds: number; volume: number; volume_mode: string };
  heartbeat: {
    url_masked: string;
    url_set: boolean;
    interval_minutes: number;
    local_active?: boolean;
    last_ping_ok?: boolean | null;
    last_ping_at?: string | null;
    last_ping_error?: string | null;
  };
  ui: { onboarded: boolean };
};

type UpdateInfo = {
  current_version: string;
  latest_version: string;
  has_update: boolean;
  release_name: string;
  notes: string;
  published_at: string;
  html_url: string;
  asset_name: string;
  asset_size: number;
  asset_url: string;
};

type UpdateProgress = {
  status: string;
  version: string;
  downloaded: number;
  total: number;
  percent: number;
  path: string;
  error?: string | null;
};

type CameraListResult = { ok: boolean; videos: string[]; audios: string[]; error?: string | null };
type ProbeCameraResult = {
  ok: boolean;
  image_path?: string | null;
  message: string;
  error?: string | null;
};
type EnrollOwnerResult = {
  ok: boolean;
  message: string;
  templates_added: number;
  error?: string | null;
};

type ControlResult = { ok: boolean; message: string; output: string; error?: string | null };
type NotifyTestResult = { ok: boolean; channel: string; sent: boolean; output: string; error?: string | null };
type AutostartResult = {
  ok: boolean;
  enabled: boolean;
  key?: string | null;
  value_name?: string | null;
  command?: string | null;
  message: string;
  error?: string | null;
  watchdog_enabled?: boolean | null;
  watchdog_task?: string | null;
  watchdog_error?: string | null;
};

// ---------------------------------------------------------------- constants & state

const PAGE = 50;
const CAPTURE_LIMIT = 500;
const POLL_MS = 2000;

const TITLES: Record<ViewName, [string, string]> = {
  overview: ['概览', '房间一直有人看着，有事才叫你。'],
  people: ['人物', '认识的人、待辨认的人，都在这里。'],
  album: ['相册', '按日期翻看每一次抓拍。'],
  events: ['事件', '每一次进出，都有记录。'],
  settings: ['设置', '只放常用的，其余收起来。'],
};

const S = {
  view: 'overview' as ViewName,
  loaded: false,
  status: null as StatusPayload | null,
  statusErr: '',
  events: [] as EventRow[],
  eventsDone: false,
  eventsLoading: false,
  eventsErr: '',
  captures: [] as CaptureDay[],
  capturesErr: '',
  vision: null as VisionSummary | null,
  appInfo: null as AppInfo | null,
  initErrors: [] as string[],
  people: null as PeoplePayload | null,
  peopleErr: '',
  peopleFilter: 'all' as 'all' | 'owner' | 'known' | 'pending',
  settings: null as SettingsData | null,
  settingsErr: '',
  autostart: null as AutostartResult | null,
  autostartBusy: false,
  controlBusy: false,
  notifyPreview: null as NotifyTestResult | null,
  notifyBusy: false,
  notifyOpen: {} as Record<string, boolean>,
  updateInfo: null as UpdateInfo | null,
  updateChecking: false,
  updateErr: '',
  updateProgress: null as UpdateProgress | null,
  updateInstalling: false,
  updateActionErr: '',
  updateDot: false,
  autoResumeTried: false,
  markTarget: null as PersonCard | null,
  markBusy: false,
  selftestPage: null as string | null,
  selftest: false,
};

let pollTimer: number | undefined;

// ---------------------------------------------------------------- helpers

function $(id: string): HTMLElement {
  return document.getElementById(id) as HTMLElement;
}

function esc(v: unknown): string {
  return String(v ?? '').replace(/[&<>"']/g, (c) => {
    switch (c) {
      case '&':
        return '&amp;';
      case '<':
        return '&lt;';
      case '>':
        return '&gt;';
      case '"':
        return '&quot;';
      default:
        return '&#39;';
    }
  });
}

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

function src(path: string | null | undefined): string {
  if (!path) return '';
  try {
    return convertFileSrc(path);
  } catch {
    return '';
  }
}

function fmtHms(time: string): string {
  if (!/^\d{6}$/.test(time)) return time;
  return `${time.slice(0, 2)}:${time.slice(2, 4)}:${time.slice(4, 6)}`;
}

function fmtHmsShort(time: string): string {
  if (!/^\d{6}$/.test(time)) return time;
  return `${time.slice(0, 2)}:${time.slice(2, 4)}`;
}

function ymd(d: Date): string {
  return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;
}

function fmtDateTime(ms: number): string {
  if (!ms) return '—';
  const d = new Date(ms);
  const now = new Date();
  const hhmm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  if (ymd(d) === ymd(now)) return `今天 ${hhmm}`;
  const y = new Date(now.getTime() - 86400000);
  if (ymd(d) === ymd(y)) return `昨天 ${hhmm}`;
  if (d.getFullYear() === now.getFullYear()) return `${d.getMonth() + 1} 月 ${d.getDate()} 日 ${hhmm}`;
  return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${hhmm}`;
}

function fmtFull(ms: number): string {
  if (!ms) return '—';
  const d = new Date(ms);
  return `${ymd(d)} ${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

function fmtIsoLocal(iso: string | null | undefined): string {
  if (!iso) return '—';
  const t = Date.parse(iso);
  if (Number.isNaN(t)) return iso;
  return fmtFull(t);
}

function fmtBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 KB';
  if (bytes < 1024 * 1024) return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

function dateLabel(date: string): string {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(date);
  if (!m) return date;
  const now = new Date();
  const y = new Date(now.getTime() - 86400000);
  const [yy, mm, dd] = [Number(m[1]), Number(m[2]), Number(m[3])];
  const cn = `${mm} 月 ${dd} 日`;
  if (date === ymd(now)) return `今天 · ${cn}`;
  if (date === ymd(y)) return `昨天 · ${cn}`;
  if (yy === now.getFullYear()) return cn;
  return `${yy} 年 ${cn}`;
}

function fmtShort(ms: number): string {
  if (!ms) return '—';
  const d = new Date(ms);
  return `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

// ---------------------------------------------------------------- event presentation

function isPromptEv(e: { kind: string }): boolean {
  return e.kind === 'stranger_mark_prompt';
}

function eventTitle(e: EvLike): string {
  if (isPromptEv(e)) return '身份标记提醒';
  const k = e.kind.toLowerCase();
  if (k.includes('owner') || e.label === 'owner') return '本人回到房间';
  if (k.includes('known') || e.label === 'known') return `${e.name || '已知访客'}进入房间`;
  if (k.includes('stranger') || e.label === 'stranger') return '陌生人进入房间';
  if (e.label === 'blocked') return '已拉黑人员出现';
  if (e.label === 'ignored') return '已忽略人员出现';
  if (k === 'demo') return '示例事件';
  return e.name || e.kind || '事件';
}

function eventChipText(e: EvLike): string {
  if (isPromptEv(e)) return '身份标记提醒';
  if (e.label === 'owner' || e.kind.includes('owner')) return '本人';
  if (e.label === 'known' || e.kind.includes('known')) return e.name || '已知访客';
  if (e.label === 'stranger' || e.kind.includes('stranger')) {
    return e.hits > 1 ? `陌生人 · 第 ${e.hits} 次` : '陌生人 · 待辨认';
  }
  if (e.label === 'blocked') return '已拉黑';
  if (e.label === 'ignored') return '已忽略';
  return e.name || e.label || '事件';
}

function eventSub(e: EvLike): string {
  if (isPromptEv(e)) return '这个陌生人已被多次拍到，等待标记身份';
  if (e.label === 'owner' || e.kind.includes('owner')) return '本人 · 仅存证';
  if (e.label === 'known' || e.kind.includes('known')) return '已标记访客';
  if (e.label === 'stranger' || e.kind.includes('stranger')) {
    return e.hits > 1 ? `未标记 · 第 ${e.hits} 次出现` : '未标记身份';
  }
  if (e.label === 'blocked') return '黑名单人员';
  if (e.label === 'ignored') return '已忽略，不再提醒';
  return e.name || e.label || e.kind;
}

function eventResult(e: EvLike): string {
  if (isPromptEv(e)) return '等待标记身份';
  if (e.label === 'owner') return '仅存证';
  if (e.label === 'blocked') return '已拉黑';
  if (e.label === 'ignored') return '已忽略';
  if (e.kind === 'demo') return '示例记录';
  return '已记录';
}

function personChip(e: EvLike): string {
  if (isPromptEv(e)) return '<span class="chip amber">待辨认</span>';
  if (e.label === 'owner' || e.kind.includes('owner')) {
    return `<span class="chip green">${esc(e.name || '本人')}</span>`;
  }
  if (e.label === 'known' || e.kind.includes('known')) {
    return `<span class="chip blue">${esc(e.name || '已知访客')}</span>`;
  }
  if (e.label === 'stranger' || e.kind.includes('stranger')) {
    const extra = e.hits > 1 ? ` · 第 ${e.hits} 次` : '';
    return `<span class="chip amber">未标记${extra}</span>`;
  }
  if (e.label === 'blocked') return '<span class="chip red">已拉黑</span>';
  if (e.label === 'ignored') return '<span class="chip gray">已忽略</span>';
  return `<span class="chip gray">${esc(e.name || e.label || '未知')}</span>`;
}

// ---------------------------------------------------------------- status helpers

function statusInfo(): { cls: 'online' | 'paused' | 'offline'; text: string } {
  const st = S.status;
  if (st && st.online) return { cls: 'online', text: '受保护中' };
  if (st && st.paused) return { cls: 'paused', text: '已暂停' };
  return { cls: 'offline', text: '离线' };
}

function ageText(): string {
  const st = S.status;
  if (!st) return '';
  const age = st.heartbeat_age_seconds;
  if (age == null) return '尚无心跳';
  const s = Math.max(0, Math.round(age));
  if (s < 60) return `${s} 秒前`;
  if (s < 3600) return `${Math.floor(s / 60)} 分钟前`;
  return `${Math.floor(s / 3600)} 小时前`;
}

function statusStripHtml(): string {
  const info = statusInfo();
  const st = S.status;
  const errMsg = S.statusErr || st?.error || '';
  const dotCls = info.cls === 'online' ? '' : ` ${info.cls}`;
  let meta = '尚无心跳记录';
  if (st && st.heartbeat_age_seconds != null) {
    meta = `心跳 ${ageText()}`;
    if (st.heartbeat_at) meta += ` · ${fmtIsoLocal(st.heartbeat_at)}`;
  } else if (st?.heartbeat_at) {
    meta = `最近心跳 ${fmtIsoLocal(st.heartbeat_at)}`;
  }
  const extras: string[] = [];
  if (st?.source) extras.push(`来源 ${esc(st.source)}`);
  if (st?.frames != null) extras.push(`已分析 ${st.frames} 帧`);
  if (st?.recording) extras.push('正在录像');
  let note = '';
  if (errMsg) note = `<span class="status-note err">${esc(errMsg)}</span>`;
  else if (st?.note) note = `<span class="status-note">${esc(st.note)}</span>`;
  else if (st?.last_error) note = `<span class="status-note err">最近错误：${esc(st.last_error)}</span>`;
  return `<div class="card status-strip">
    <span class="status-badge"><i class="dot${dotCls}"></i>${info.text}</span>
    <span class="status-meta">${esc(meta)}</span>
    ${extras.map((x) => `<span class="muted">${x}</span>`).join('')}
    ${note}
  </div>`;
}

function updateStatusUI(): void {
  const info = statusInfo();
  const dot = $('sidebar-dot');
  dot.className = `dot${info.cls === 'online' ? '' : ' ' + info.cls}`;
  const age = S.status && S.status.heartbeat_age_seconds != null ? ` · ${ageText()}` : '';
  $('sidebar-status-text').innerHTML = `<b>${info.text}</b>${esc(age)}`;

  const pill = $('status-error-pill');
  const err = S.statusErr || S.status?.error || '';
  if (err) {
    pill.hidden = false;
    pill.textContent = `状态读取失败：${err}`;
    pill.title = err;
  } else {
    pill.hidden = true;
    pill.textContent = '';
  }

  const count = $('nav-people-count');
  const pending = S.vision?.stranger_pending ?? 0;
  if (pending > 0) {
    count.hidden = false;
    count.textContent = String(pending);
  } else {
    count.hidden = true;
  }

  const strip = document.getElementById('status-strip-wrap');
  if (strip) strip.innerHTML = statusStripHtml();

  // F7-B3：监控未运行横幅（onboarded 且非 online 时显示；默认隐藏）
  const banner = document.getElementById('monitor-banner');
  if (banner) banner.hidden = !monitorBannerVisible();

  const ver = $('sidebar-version');
  ver.textContent = S.appInfo ? `版本 ${S.appInfo.version}` : 'room-watch';
}

// ---------------------------------------------------------------- F7-B3：监控横幅 / 更新红点

function monitorBannerVisible(): boolean {
  const onboarded = !!(S.settings && S.settings.ui && S.settings.ui.onboarded);
  return onboarded && !(S.status && S.status.online);
}

function monitorBannerHtml(): string {
  const show = monitorBannerVisible();
  const sub = S.status?.paused
    ? '监控已暂停，点击右侧按钮可立即重新开始。'
    : '点击右侧按钮可立即开始监控；抓拍与通知会随之恢复。';
  return `<div class="card monitor-banner" id="monitor-banner"${show ? '' : ' hidden'}>
    <div class="monitor-banner-text">
      <b>监控当前未运行</b>
      <span class="sub">${esc(sub)}</span>
    </div>
    <div class="btn-row"><button class="btn primary small" type="button" data-action="start-monitor"${S.controlBusy ? ' disabled' : ''}>开始监控</button></div>
  </div>`;
}

function syncNavDot(): void {
  const dot = document.getElementById('nav-settings-dot');
  if (dot) dot.hidden = !S.updateDot;
}

// ---------------------------------------------------------------- overview

const FIGURE_SVG = `<svg class="figure" viewBox="0 0 200 230" fill="none" aria-hidden="true">
  <defs><linearGradient id="fg" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#9fe6ff" stop-opacity=".55"/><stop offset="1" stop-color="#2f7fa3" stop-opacity=".35"/></linearGradient></defs>
  <circle cx="100" cy="66" r="36" fill="url(#fg)"/><path d="M38 230c4-56 28-92 62-92s58 36 62 92z" fill="url(#fg)"/>
</svg>`;

function renderOverview(): void {
  const el = $('view-overview');
  if (!S.loaded) {
    el.innerHTML = '<div class="loading-block">正在加载概览…</div>';
    return;
  }
  const st = S.status;
  const latestDay = S.captures[0];
  const cap: CaptureItem | undefined = latestDay?.items[0];
  const latestEv: EvLike | undefined = S.events[0] || st?.recent_events?.[0];
  const pending = S.vision?.stranger_pending ?? 0;

  // --- hero
  const stamp = cap && latestDay ? `${latestDay.date} ${fmtHms(cap.time)}` : '暂无抓拍';
  const heroVisual = cap
    ? `<img class="hero-img" src="${esc(src(cap.jpg))}" alt="最近一次抓拍" data-fallback>`
    : FIGURE_SVG;
  const tags: string[] = [];
  if (latestEv) tags.push(`<span class="chip glass">${esc(eventChipText(latestEv))}</span>`);
  if (cap?.mp4) tags.push('<span class="chip glass">含录像</span>');
  else if (cap?.mp4_pending) tags.push('<span class="chip glass">录像生成中</span>');

  const meta = cap && latestDay
    ? `${latestDay.date} ${fmtHms(cap.time)} · 已留存 1 张照片${cap.mp4 ? ' + 录像' : cap.mp4_pending ? ' · 录像生成中' : ''}`
    : latestEv
      ? `${fmtFull(latestEv.ts_ms)} · 暂无抓拍图片`
      : '还没有抓拍记录';

  const heroChips: string[] = [];
  if (latestEv) {
    if (isPromptEv(latestEv)) {
      heroChips.push('<span class="chip amber">身份标记提醒</span>');
    } else if (latestEv.label === 'owner') {
      heroChips.push('<span class="chip green">本人</span>');
    } else if (latestEv.label === 'known') {
      heroChips.push(`<span class="chip blue">${esc(latestEv.name || '已知访客')}</span>`);
    } else if (latestEv.label === 'stranger') {
      if (latestEv.hits > 1) heroChips.push(`<span class="chip amber">第 ${latestEv.hits} 次出现</span>`);
      heroChips.push('<span class="chip gray">未标记身份</span>');
    }
    heroChips.push(`<span class="chip gray">${esc(fmtDateTime(latestEv.ts_ms))}</span>`);
  }

  const heroButtons: string[] = [];
  if (cap) {
    const title = latestEv ? eventTitle(latestEv) : stamp;
    const sub = `${stamp}${latestEv ? ' · ' + eventSub(latestEv) : ''}`;
    if (cap.mp4) {
      heroButtons.push(
        `<button class="btn primary" type="button" data-action="open-media" data-jpg="${esc(cap.jpg)}" data-mp4="${esc(cap.mp4)}" data-title="${esc(title)}" data-sub="${esc(sub)}">查看录像</button>`,
      );
      heroButtons.push(
        `<button class="btn" type="button" data-action="open-media" data-jpg="${esc(cap.jpg)}" data-mp4="" data-title="${esc(title)}" data-sub="${esc(sub)}">查看照片</button>`,
      );
    } else {
      heroButtons.push(
        `<button class="btn primary" type="button" data-action="open-media" data-jpg="${esc(cap.jpg)}" data-mp4="" data-title="${esc(title)}" data-sub="${esc(sub)}">查看照片</button>`,
      );
      if (cap.mp4_pending) {
        heroButtons.push('<button class="btn" type="button" disabled>录像生成中…</button>');
      }
    }
  }
  if (pending > 0) {
    heroButtons.push('<button class="btn" type="button" data-action="go-people">标记身份</button>');
  }

  const hero = `<div class="card hero">
    <div class="capture">
      ${heroVisual}
      <div class="grain"></div>
      <span class="stamp">${esc(stamp)}</span>
      <div class="tag">${tags.join('')}</div>
    </div>
    <div class="hero-body">
      <span class="eyebrow">最近一次抓拍</span>
      <h2>${esc(latestEv ? eventTitle(latestEv) : '暂无抓拍记录')}</h2>
      <p class="meta">${esc(meta)}</p>
      <div class="chips">${heroChips.join('')}</div>
      <div class="btn-row">${heroButtons.join('')}</div>
    </div>
  </div>`;

  // --- stats
  const totalShots = S.captures.reduce((n, d) => n + d.items.length, 0);
  const totalBytes = S.captures.reduce((n, d) => n + d.items.reduce((m, i) => m + i.bytes, 0), 0);
  const todayEvents = st && st.events_today != null ? st.events_today : null;
  const pendingVal = S.vision ? String(S.vision.stranger_pending) : '—';
  const pendingSub = !S.vision || !S.vision.available
    ? S.vision?.error
      ? '识别库读取失败'
      : '识别库尚未就绪'
    : S.vision.stranger_pending > 0
      ? '陌生面孔等待标记'
      : '暂无待辨认人物';
  const stats = `<div class="stats">
    <div class="card stat"><div class="k">今日事件</div><div class="v">${todayEvents == null ? '—' : todayEvents}<small>次</small></div><div class="s">${todayEvents == null ? '监控未运行，暂无实时计数' : '来自监控实时状态'}</div></div>
    <div class="card stat"><div class="k">待辨认人物</div><div class="v">${pendingVal}<small>位</small></div><div class="s">${esc(pendingSub)}</div></div>
    <div class="card stat"><div class="k">抓拍留存</div><div class="v">${totalShots}<small>张</small></div><div class="s">${S.captures.length} 天 · ${esc(fmtBytes(totalBytes))}</div></div>
  </div>`;

  // --- callout (stranger prompt)
  const promptEv = S.events.find((e) => isPromptEv(e));
  const maxHits = Math.max(0, ...(S.vision?.strangers ?? []).map((s) => s.hits));
  let callout = '';
  if (pending > 0 || promptEv) {
    const hits = promptEv?.hits || maxHits || pending;
    const text = hits > 1 ? `这个陌生面孔已出现 ${hits} 次` : `有 ${Math.max(pending, 1)} 个陌生面孔等待辨认`;
    const extra = pending > 1 ? ` 另有 ${pending - 1} 个待辨认人物。` : '';
    callout = `<div class="card callout" id="stranger-callout">
      <div class="ico">
        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="12" cy="8" r="3.4"/><path d="M5 20c.7-3.6 3.2-5.6 7-5.6s6.3 2 7 5.6"/><path d="M19.5 3.5v4M17.5 5.5h4"/></svg>
      </div>
      <div>
        <b>${esc(text)}</b>
        <span class="sub">标记之后，下次会用名字认出来，不会再反复询问。${esc(extra)}</span>
      </div>
      <div class="btn-row"><button class="btn primary small" type="button" data-action="go-people">标记身份</button></div>
    </div>`;
  }

  // --- recent events (5)
  const recent: EvLike[] = S.events.length > 0 ? S.events.slice(0, 5) : (st?.recent_events ?? []).slice(0, 5);
  const rowsHtml = recent.length > 0
    ? recent.map((e, i) => {
        const hasMedia = !!(e.snapshot_path || e.video_path);
        const thumb = e.snapshot_path
          ? `<div class="thumb"><img src="${esc(src(e.snapshot_path))}" alt="" loading="lazy" data-fallback></div>`
          : `<div class="thumb${i % 2 ? ' alt' : ''}"><i></i></div>`;
        const attrs = hasMedia
          ? ` data-action="open-media" data-jpg="${esc(e.snapshot_path ?? '')}" data-mp4="${esc(e.video_path ?? '')}" data-title="${esc(eventTitle(e))}" data-sub="${esc(fmtFull(e.ts_ms))}"`
          : '';
        return `<div class="row${hasMedia ? ' clickable' : ''}"${attrs}>
          ${thumb}
          <div class="t">${esc(fmtDateTime(e.ts_ms))}</div>
          <div class="d"><b>${esc(eventTitle(e))}</b><span>${esc(eventSub(e))}</span></div>
          <div class="r">${esc(eventResult(e))}</div>
        </div>`;
      }).join('')
    : `<div class="empty">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6"><path d="M4 6h16M4 12h16M4 18h10"/></svg>
        <b>还没有事件记录</b>监控检测到有人进入时，会在这里留下记录。
      </div>`;

  const errBanner = S.eventsErr
    ? `<div class="error-block"><b>事件读取失败</b>${esc(S.eventsErr)}<button class="btn small" type="button" data-action="refresh-events">重试</button></div>`
    : '';

  const firstRunHint =
    !latestEv && totalShots === 0
      ? `<div class="card callout" id="first-run-hint">
      <div class="ico">
        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M12 3l1.8 4.2L18 9l-4.2 1.8L12 15l-1.8-4.2L6 9l4.2-1.8z"/><path d="M18.5 15.5l.8 1.8 1.8.8-1.8.8-.8 1.8-.8-1.8-1.8-.8 1.8-.8z"/></svg>
      </div>
      <div>
        <b>首次使用？</b>
        <span class="sub">打开使用指导，几分钟完成摄像头、微信通知与本人识别设置。</span>
      </div>
      <div class="btn-row"><button class="btn primary small" type="button" data-action="open-wizard">打开使用指导</button></div>
    </div>`
      : '';

  el.innerHTML = `<div id="status-strip-wrap">${statusStripHtml()}</div>
    ${monitorBannerHtml()}
    ${errBanner}
    ${hero}
    ${stats}
    ${callout}
    ${firstRunHint}
    <div class="section-head"><h3>最近事件</h3><a href="#" data-action="go-events">全部</a></div>
    <div class="card list">${rowsHtml}</div>`;
  hookImgFallbacks(el);
}

// ---------------------------------------------------------------- events page

function renderEvents(): void {
  const el = $('view-events');
  if (!S.loaded) {
    el.innerHTML = '<div class="loading-block">正在加载事件…</div>';
    return;
  }
  if (S.eventsErr) {
    el.innerHTML = `<div class="error-block"><b>事件读取失败</b>${esc(S.eventsErr)}<button class="btn small" type="button" data-action="refresh-events">重试</button></div>`;
    return;
  }
  const toolbar = `<div class="toolbar">
    <span class="muted">${S.eventsDone ? `共 ${S.events.length} 条` : `已加载 ${S.events.length} 条`}</span>
    <span class="spacer"></span>
    <button class="btn small" type="button" data-action="refresh-events">刷新</button>
  </div>`;

  if (S.events.length === 0) {
    el.innerHTML = `${toolbar}<div class="card empty">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6"><path d="M4 6h16M4 12h16M4 18h10"/></svg>
      <b>还没有事件记录</b>监控检测到有人进入时，会在这里留下记录。
    </div>`;
    return;
  }

  const rows = S.events
    .map((e) => {
      const promptCls = isPromptEv(e) ? ' row-prompt' : '';
      const promptChip = isPromptEv(e) ? '<span class="chip amber">身份标记提醒</span>' : '';
      return `<tr class="clickable${promptCls}" data-action="event-detail" data-id="${e.id}">
        <td class="time">${esc(fmtDateTime(e.ts_ms))}</td>
        <td class="ev"><b>${esc(eventTitle(e))}</b>${promptChip}</td>
        <td class="name">${personChip(e)}</td>
        <td class="res">${esc(eventResult(e))}</td>
      </tr>`;
    })
    .join('');

  const more = S.eventsDone
    ? '<div class="load-more muted">已加载全部</div>'
    : `<div class="load-more"><button class="btn" type="button" data-action="load-more-events"${S.eventsLoading ? ' disabled' : ''}>${S.eventsLoading ? '加载中…' : '加载更多'}</button></div>`;

  el.innerHTML = `${toolbar}
    <div class="card" style="overflow:hidden">
      <table class="events">
        <thead><tr><th>时间</th><th>事件</th><th>人物</th><th>处理</th></tr></thead>
        <tbody>${rows}</tbody>
      </table>
    </div>
    ${more}`;
}

// ---------------------------------------------------------------- album page

function renderAlbum(): void {
  const el = $('view-album');
  if (!S.loaded) {
    el.innerHTML = '<div class="loading-block">正在加载相册…</div>';
    return;
  }
  if (S.capturesErr) {
    el.innerHTML = `<div class="error-block"><b>相册读取失败</b>${esc(S.capturesErr)}<button class="btn small" type="button" data-action="refresh-all">重试</button></div>`;
    return;
  }
  if (S.captures.length === 0) {
    el.innerHTML = `<div class="card empty">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6"><rect x="3" y="5" width="18" height="14" rx="3"/><circle cx="8.5" cy="10" r="1.4"/><path d="M21 15.5l-4.5-4.2L7 19"/></svg>
      <b>还没有抓拍照片</b>监控触发后会按日期归档到这里。
    </div>`;
    return;
  }
  const html = S.captures
    .map((day) => {
      const shots = day.items
        .map((item) => {
          const time = fmtHms(item.time);
          const title = `${day.date} ${time}`;
          const sub = `${fmtBytes(item.bytes)}${item.mp4 ? ' · 含录像' : item.mp4_pending ? ' · 录像生成中' : ''}`;
          return `<button class="shot" type="button" data-action="open-media" data-jpg="${esc(item.jpg)}" data-mp4="${esc(item.mp4 ?? '')}" data-title="${esc(title)}" data-sub="${esc(sub)}">
            <i></i>
            <img src="${esc(src(item.jpg))}" alt="${esc(title)}" loading="lazy" data-fallback>
            <em>${esc(fmtHmsShort(item.time))}</em>
            ${item.mp4 ? '<span class="shot-video">▶ 录像</span>' : item.mp4_pending ? '<span class="shot-video">录像生成中</span>' : ''}
          </button>`;
        })
        .join('');
      return `<div class="date-label">${esc(dateLabel(day.date))} · ${day.items.length} 张</div>
        <div class="grid-album">${shots}</div>`;
    })
    .join('');
  el.innerHTML = html;
  hookImgFallbacks(el);
}

// ---------------------------------------------------------------- people page (P3c)

const PERSON_CHIP: Record<string, { cls: string; text: string }> = {
  owner: { cls: 'green', text: '本人' },
  known: { cls: 'blue', text: '已知访客' },
  stranger: { cls: 'amber', text: '待辨认' },
  ignored: { cls: 'gray', text: '已忽略' },
  blocked: { cls: 'red', text: '已拉黑' },
};

function personFilterKey(kind: string): 'owner' | 'known' | 'pending' {
  if (kind === 'owner') return 'owner';
  if (kind === 'known') return 'known';
  return 'pending';
}

function personCardHtml(p: PersonCard, idx: number): string {
  const letter = String.fromCharCode(65 + (idx % 26));
  const unnamed = !p.name;
  const label = p.name || `未标记 ${letter}`;
  const initial = (p.name || letter).slice(0, 1).toUpperCase();
  let avatarCls = '';
  if (p.kind === 'stranger') avatarCls = idx % 2 === 0 ? 'warm' : 'violet';
  else if (p.kind === 'known') avatarCls = 'mint';
  else if (p.kind === 'ignored' || p.kind === 'blocked') avatarCls = 'gray';
  const face = p.best_face_path
    ? `<img src="${esc(src(p.best_face_path))}" alt="" loading="lazy" data-fallback>`
    : esc(initial);
  let sub = '';
  if (p.kind === 'owner') sub = `已注册 · ${p.templates_count} 个模板（含暗光模板）`;
  else if (p.kind === 'known') sub = `已标记为${p.kind === 'known' ? '已知访客' : '人物'} · 出现 ${p.hits} 次 · 最近 ${fmtShort(p.last_seen)}`;
  else if (p.kind === 'stranger') sub = `首见 ${fmtShort(p.first_seen)} · 最近 ${fmtShort(p.last_seen)} · 出现 ${p.hits} 次`;
  else if (p.kind === 'ignored') sub = `已忽略 · 出现 ${p.hits} 次 · 最近 ${fmtShort(p.last_seen)}`;
  else if (p.kind === 'blocked') sub = `已拉黑 · 出现 ${p.hits} 次 · 最近 ${fmtShort(p.last_seen)}`;
  else sub = `出现 ${p.hits} 次 · 最近 ${fmtShort(p.last_seen)}`;
  const chip = PERSON_CHIP[p.kind] || { cls: 'gray', text: p.kind || '人物' };
  const actions: string[] = [];
  if (p.kind === 'stranger') {
    actions.push(`<button class="btn primary small" type="button" data-action="open-mark" data-person-id="${p.person_id}">标记身份</button>`);
    actions.push(`<button class="btn ghost small" type="button" data-action="ignore-person" data-person-id="${p.person_id}">忽略</button>`);
    actions.push(`<button class="btn ghost small" type="button" data-action="block-person" data-person-id="${p.person_id}">拉黑</button>`);
  }
  if (p.kind === 'known' || p.kind === 'owner') {
    // 已登记身份的「再次增强」入口：复用同一标记弹层（预填原身份/称呼）
    actions.push(`<button class="btn ghost small" type="button" data-action="open-mark" data-person-id="${p.person_id}">增强特征</button>`);
  }
  if (p.recent_embedding_id != null) {
    actions.push(`<button class="btn ghost small" type="button" data-action="split-person" data-person-id="${p.person_id}" data-embedding-id="${p.recent_embedding_id}">拆分最近一次</button>`);
  }
  const actionsHtml = actions.length ? `<div class="btn-row">${actions.join('')}</div>` : '';
  return `<div class="card person${p.kind === 'stranger' ? ' pending' : ''}" data-kind="${esc(p.kind)}" data-person-id="${p.person_id}" data-cluster-id="${p.cluster_id}">
    <div class="person-head">
      <div class="avatar ${avatarCls}">${face}</div>
      <div>
        <p class="name">${esc(label)}${unnamed ? '' : ''}</p>
        <p class="sub">${esc(sub)}</p>
      </div>
    </div>
    <div class="chips"><span class="chip ${chip.cls}">${esc(chip.text)}</span>${p.kind === 'stranger' && p.hits > 1 ? `<span class="chip gray">已出现 ${p.hits} 次</span>` : ''}</div>
    ${actionsHtml}
  </div>`;
}

function renderPeople(): void {
  const el = $('view-people');
  if (!S.loaded) {
    el.innerHTML = '<div class="loading-block">正在加载人物…</div>';
    return;
  }
  const payload = S.people;
  const err = S.peopleErr || payload?.error || '';
  const f = S.peopleFilter;
  const people = payload?.people ?? [];
  const owner = payload?.owner;

  const seg = (['all', 'owner', 'known', 'pending'] as const)
    .map((k) => {
      const text = k === 'all' ? '全部' : k === 'owner' ? '本人' : k === 'known' ? '已知' : '待辨认';
      return `<button type="button" class="${f === k ? 'on' : ''}" data-action="people-filter" data-filter="${k}">${text}</button>`;
    })
    .join('');

  const cards: string[] = [];
  const hasOwnerCard = people.some((p) => p.kind === 'owner');
  if (owner?.registered && !hasOwnerCard && (f === 'all' || f === 'owner')) {
    const initial = (owner.name || '本').slice(0, 1).toUpperCase();
    cards.push(`<div class="card person" data-kind="owner">
      <div class="person-head">
        <div class="avatar">${esc(initial)}</div>
        <div>
          <p class="name">${esc(owner.name || '本人')}</p>
          <p class="sub">已注册 · ${owner.templates_count} 个模板（含暗光模板）</p>
        </div>
      </div>
      <div class="chips"><span class="chip green">本人</span></div>
    </div>`);
  }
  people.forEach((p, idx) => {
    if (f !== 'all' && personFilterKey(p.kind) !== f) return;
    cards.push(personCardHtml(p, idx));
  });

  let body = '';
  if (err) {
    body += `<div class="error-block"><b>人物读取失败</b>${esc(err)}<button class="btn small" type="button" data-action="refresh-people">重试</button></div>`;
  }
  if (!payload || !payload.available) {
    if (!err) {
      body += `<div class="card empty people-empty">
        <b>人物档案尚未就绪</b>监控识别到人脸后，会在这里出现待辨认人物。
      </div>`;
    }
  } else if (cards.length === 0) {
    body += `<div class="card empty people-empty">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6"><circle cx="9" cy="8" r="3.2"/><path d="M3.5 19.5c.6-3.2 2.8-5 5.5-5s4.9 1.8 5.5 5"/><path d="M16 5.2a3 3 0 0 1 0 5.6"/><path d="M17.5 14.8c1.7.7 2.8 2.4 3 4.7"/></svg>
      <b>${f === 'all' ? '还没有人物记录' : '这个筛选下暂无人物'}</b>${f === 'all' ? '监控识别到人脸后，会在这里出现待辨认人物。' : '切换「全部」查看其他人物。'}
    </div>`;
  } else {
    body += `<div class="people">${cards.join('')}</div>`;
  }

  const pending = people.filter((p) => p.kind === 'stranger').length;
  el.innerHTML = `<div class="people-toolbar">
      <div class="seg" id="people-seg">${seg}</div>
      <span class="muted">共 ${people.length} 位${owner?.registered ? ` · 本人：${esc(owner.name || '已注册')}` : ' · 本人尚未注册'}${pending > 0 ? ` · 待辨认 ${pending}` : ''}</span>
      <span class="spacer"></span>
      <button class="btn small" type="button" data-action="refresh-people">刷新</button>
    </div>
    ${body}`;
  hookImgFallbacks(el);
}

function findPerson(personId: number): PersonCard | undefined {
  return (S.people?.people ?? []).find((p) => p.person_id === personId);
}

function syncMarkKind(): void {
  const kind = ($('mark-kind') as HTMLSelectElement).value;
  const nameInput = $('mark-name') as HTMLInputElement;
  if (kind === 'owner') {
    nameInput.value = S.people?.owner?.name || '本人';
    nameInput.disabled = true;
    nameInput.placeholder = '本人';
  } else {
    nameInput.disabled = false;
    nameInput.placeholder = '例如：小李';
  }
}

function openMarkModal(p: PersonCard): void {
  S.markTarget = p;
  const sub =
    p.kind === 'owner'
      ? `为本人${p.name ? `「${p.name}」` : ''}增强特征`
      : p.kind === 'known' && p.name
        ? `为「${p.name}」增强特征 / 更新称呼`
        : `为待辨认人物 #${p.person_id} 标记称呼`;
  $('mark-modal-sub').textContent = `${sub} · 出现 ${p.hits} 次`;
  ($('mark-name') as HTMLInputElement).value = p.name || '';
  // 已登记身份合理预选：owner → 本人；known → 家人；陌生人默认访客
  const kindSel = $('mark-kind') as HTMLSelectElement;
  kindSel.value = p.kind === 'owner' ? 'owner' : p.kind === 'known' ? 'family' : 'guest';
  syncMarkKind();
  if (p.kind !== 'owner' && p.kind !== 'known') {
    ($('mark-name') as HTMLInputElement).value = p.name || '';
  }
  const err = $('mark-error');
  err.hidden = true;
  err.textContent = '';
  $('mark-modal').hidden = false;
  window.setTimeout(() => ($('mark-name') as HTMLInputElement).focus(), 30);
}

function closeMarkModal(): void {
  $('mark-modal').hidden = true;
  S.markTarget = null;
}

function showMarkError(msg: string): void {
  const err = $('mark-error');
  err.hidden = false;
  err.textContent = msg;
}

async function confirmMark(): Promise<void> {
  const p = S.markTarget;
  if (!p || S.markBusy) return;
  const kind = ($('mark-kind') as HTMLSelectElement).value;
  const isOwner = kind === 'owner';
  const name = isOwner ? (S.people?.owner?.name || '本人') : ($('mark-name') as HTMLInputElement).value.trim();
  if (!isOwner) {
    if (!name) return showMarkError('请填写称呼');
    if ([...name].length > 32) return showMarkError('称呼不能超过 32 个字符');
    if (/[\u0000-\u001f\u007f]/.test(name)) return showMarkError('称呼不能包含控制字符');
  }
  S.markBusy = true;
  const btn = $('mark-confirm') as HTMLButtonElement;
  btn.disabled = true;
  try {
    const res = await invoke<MarkResult>('mark_person', {
      req: { person_id: p.person_id, cluster_id: p.cluster_id, action: 'name', name, kind },
    });
    closeMarkModal();
    toast(res.message || (isOwner ? `已标记为本人「${name}」` : `已标记为「${name}」——之后按名字认出`));
    await refreshPeopleRelated();
  } catch (e) {
    showMarkError(String(e));
  } finally {
    S.markBusy = false;
    btn.disabled = false;
  }
}

async function refreshPeopleRelated(): Promise<void> {
  const [pR, vR] = await Promise.allSettled([
    invoke<PeoplePayload>('list_people'),
    invoke<VisionSummary>('get_vision_summary'),
  ]);
  if (pR.status === 'fulfilled') {
    S.people = pR.value;
    S.peopleErr = pR.value.error || '';
  } else {
    S.peopleErr = String(pR.reason);
  }
  if (vR.status === 'fulfilled') {
    S.vision = vR.value;
  } else {
    S.vision = { available: false, stranger_pending: 0, strangers: [], error: String(vR.reason) };
  }
  renderPeople();
  renderOverview();
  updateStatusUI();
  hookImgFallbacks($('view-people'));
  hookImgFallbacks($('view-overview'));
}

async function doPersonAction(p: PersonCard, action: 'ignore' | 'block' | 'split', embeddingId?: number): Promise<void> {
  try {
    const req: Record<string, unknown> = { person_id: p.person_id, cluster_id: p.cluster_id, action };
    if (embeddingId != null) req.embedding_id = embeddingId;
    const res = await invoke<MarkResult>('mark_person', { req });
    toast(res.message || '已完成');
    await refreshPeopleRelated();
  } catch (e) {
    toast(`操作失败：${String(e)}`);
  }
}

async function openPeopleForMark(): Promise<void> {
  switchView('people');
  S.peopleFilter = 'pending';
  renderPeople();
  const first = (S.people?.people ?? []).find((p) => p.kind === 'stranger');
  if (!first) {
    toast('暂无待辨认人物');
    return;
  }
  const card = document.querySelector(`#view-people .person[data-person-id="${first.person_id}"]`) as HTMLElement | null;
  card?.scrollIntoView({ behavior: 'smooth', block: 'center' });
  openMarkModal(first);
}

// ---------------------------------------------------------------- settings page (P3c)

const INT_RULES: Record<string, [number, number, string]> = {
  camera_index: [0, 64, '摄像头编号需在 0–64 之间'],
  snapshot_keep_days: [1, 365, '保留天数需在 1–365 之间'],
  record_pre_roll_seconds: [0, 30, '预录秒数需在 0–30 之间'],
  record_max_seconds: [10, 600, '最长录像需在 10–600 秒之间'],
  vision_prompt_after_hits: [1, 20, '提醒次数需在 1–20 之间'],
  voice_cooldown_seconds: [0, 600, '冷却时间需在 0–600 秒之间'],
  voice_volume_pct: [0, 100, '播报音量需在 0–100 之间'],
  heartbeat_interval_minutes: [1, 1440, '心跳间隔需在 1–1440 分钟之间'],
};
const FLOAT_RULES: Record<string, [number, number, string]> = {
  storage_max_total_gb: [1, 1000, '容量上限需在 1–1000 GB 之间'],
  vision_threshold_high: [0.01, 0.99, '高阈值需在 0.01–0.99 之间'],
  vision_threshold_low: [0.01, 0.99, '低阈值需在 0.01–0.99 之间'],
  vision_threshold_cluster: [0.01, 0.99, '聚类阈值需在 0.01–0.99 之间'],
};
const INT_KEYS = new Set(Object.keys(INT_RULES));
const FLOAT_KEYS = new Set(Object.keys(FLOAT_RULES));

/** 凭据类字段：后端只回掩码，输入框 value 留空，留空 / 含 *** 不覆盖已有值。 */
const SECRET_KEYS = new Set([
  'notify_wecom_webhook',
  'notify_webhook_url',
  'notify_wxpusher_app_token',
  'notify_serverchan_sendkey',
  'monitor_heartbeat_url',
]);

type NotifyChannelId = 'wecom_bot' | 'webhook' | 'wxpusher' | 'serverchan';
const NOTIFY_CHANNEL_IDS: NotifyChannelId[] = ['wecom_bot', 'webhook', 'wxpusher', 'serverchan'];
const NOTIFY_CHANNEL_NAMES: Record<NotifyChannelId, string> = {
  wecom_bot: '企业微信机器人',
  webhook: '自定义 Webhook',
  wxpusher: 'WxPusher',
  serverchan: 'Server酱',
};

function notifyChannelName(id: string): string {
  return (NOTIFY_CHANNEL_NAMES as Record<string, string>)[id] || id;
}

function baselineFor(key: string, s: SettingsData): string | number | boolean {
  switch (key) {
    case 'camera_index':
      return s.camera.index;
    case 'camera_source':
      return s.camera.source ?? '';
    case 'notify_channel':
      return s.notify.channel;
    case 'notify_wecom_send_video':
      return s.notify.wecom_bot.send_video;
    case 'notify_wecom_events':
      return s.notify.wecom_bot.events;
    case 'notify_webhook_events':
      return s.notify.webhook.events;
    case 'notify_webhook_digest':
      return s.notify.webhook.digest;
    case 'notify_wxpusher_uid':
      return s.notify.wxpusher.uid ?? '';
    case 'notify_wxpusher_events':
      return s.notify.wxpusher.events;
    case 'notify_wxpusher_digest':
      return s.notify.wxpusher.digest;
    case 'notify_serverchan_events':
      return s.notify.serverchan.events;
    case 'notify_serverchan_digest':
      return s.notify.serverchan.digest;
    case 'snapshot_keep_days':
      return s.snapshot.keep_days;
    case 'storage_max_total_gb':
      return s.storage.max_total_gb;
    case 'record_pre_roll_seconds':
      return s.record.pre_roll_seconds;
    case 'record_max_seconds':
      return s.record.max_seconds;
    case 'vision_low_light_enabled':
      return s.vision.low_light_enabled;
    case 'vision_threshold_high':
      return s.vision.threshold_high;
    case 'vision_threshold_low':
      return s.vision.threshold_low;
    case 'vision_threshold_cluster':
      return s.vision.threshold_cluster;
    case 'vision_prompt_after_hits':
      return s.vision.prompt_after_hits;
    case 'voice_enabled':
      return s.voice.enabled;
    case 'voice_text':
      return s.voice.text;
    case 'voice_cooldown_seconds':
      return s.voice.cooldown_seconds;
    case 'voice_volume_pct':
      return Math.round(s.voice.volume * 100);
    case 'voice_volume_mode':
      return s.voice.volume_mode;
    case 'heartbeat_interval_minutes':
      return s.heartbeat.interval_minutes;
    default:
      return '';
  }
}

function localValidate(key: string, raw: string): string {
  if (INT_RULES[key]) {
    const t = raw.trim();
    if (!/^\d+$/.test(t)) return '请输入整数';
    const n = Number(t);
    const [mn, mx, msg] = INT_RULES[key];
    return n < mn || n > mx ? msg : '';
  }
  if (FLOAT_RULES[key]) {
    const t = raw.trim();
    if (t === '' || Number.isNaN(Number(t))) return '请输入数字';
    const n = Number(t);
    const [mn, mx, msg] = FLOAT_RULES[key];
    return n < mn || n > mx ? msg : '';
  }
  if (key === 'notify_wecom_webhook' || key === 'notify_webhook_url' || key === 'monitor_heartbeat_url') {
    const t = raw.trim();
    if (t === '' || t.includes('***')) return '';
    const maxLen = key === 'monitor_heartbeat_url' ? 1024 : 2048;
    if (t.length > maxLen) return `地址过长（最多 ${maxLen} 字符）`;
    if (/\s/.test(t)) return '地址不能包含空白字符';
    if (!/^https?:\/\//i.test(t)) return '需以 http:// 或 https:// 开头';
    return '';
  }
  if (key === 'notify_wxpusher_app_token' || key === 'notify_serverchan_sendkey') {
    const t = raw.trim();
    if (t === '' || t.includes('***')) return '';
    if ([...t].length > 512) return '长度过长（最多 512 字符）';
    if (/[\s\u0000-\u001f\u007f]/.test(t)) return '不能包含空白或控制字符';
    return '';
  }
  if (key === 'notify_wxpusher_uid') {
    const t = raw.trim();
    if ([...t].length > 256) return '长度过长（最多 256 字符）';
    if (/[\u0000-\u001f\u007f]/.test(t)) return '不能包含控制字符';
    return '';
  }
  if (key === 'camera_source') {
    const t = raw.trim();
    if (t.length > 1024) return '地址过长（最多 1024 字符）';
    if (/[\u0000-\u001f\u007f]/.test(t)) return '不能包含控制字符';
    return '';
  }
  if (key === 'voice_text') {
    const t = raw.trim();
    const n = [...t].length;
    if (n < 1 || n > 200) return '文案需为 1–200 个字符';
    if (/[\u0000-\u001f\u007f]/.test(t)) return '不能包含控制字符';
    return '';
  }
  return '';
}

function parseSettingValue(key: string, raw: string): unknown {
  if (INT_KEYS.has(key)) return Math.trunc(Number(raw.trim()));
  if (FLOAT_KEYS.has(key)) return Number(raw.trim());
  return raw.trim();
}

function inputRow(
  label: string,
  key: string,
  type: 'text' | 'number',
  value: string | number,
  opts: { placeholder?: string; step?: string; hint?: string; narrow?: boolean } = {},
): string {
  const attrs = [
    `type="${type}"`,
    `data-key="${key}"`,
    `value="${esc(String(value))}"`,
    opts.placeholder ? `placeholder="${esc(opts.placeholder)}"` : '',
    opts.step ? `step="${opts.step}"` : '',
    type === 'number' ? 'min="0"' : '',
    `class="${opts.narrow ? 'narrow' : ''}"`,
  ]
    .filter(Boolean)
    .join(' ');
  return `<div class="set-row">
    <div class="lab">${esc(label)}</div>
    <div class="ctl">
      <div class="ctl-inline">${type === 'number' ? `<input ${attrs}>` : `<input ${attrs}>`}</div>
      ${opts.hint ? `<span class="set-hint">${esc(opts.hint)}</span>` : ''}
      <small class="field-err" data-err-for="${key}"></small>
    </div>
  </div>`;
}

function selectRow(
  label: string,
  key: string,
  value: string,
  options: Array<[string, string]>,
  hint = '',
): string {
  const opts = options
    .map(([v, t]) => `<option value="${esc(v)}"${v === value ? ' selected' : ''}>${esc(t)}</option>`)
    .join('');
  return `<div class="set-row">
    <div class="lab">${esc(label)}</div>
    <div class="ctl">
      <select data-key="${key}">${opts}</select>
      ${hint ? `<span class="set-hint">${esc(hint)}</span>` : ''}
      <small class="field-err" data-err-for="${key}"></small>
    </div>
  </div>`;
}

function checkboxRow(label: string, key: string, checked: boolean, hint = ''): string {
  return `<div class="set-row">
    <div class="lab">${esc(label)}</div>
    <div class="ctl">
      <div class="ctl-inline"><label class="switch"><input type="checkbox" data-key="${key}"${checked ? ' checked' : ''}> ${checked ? '开启' : '关闭'}</label></div>
      ${hint ? `<span class="set-hint">${esc(hint)}</span>` : ''}
      <small class="field-err" data-err-for="${key}"></small>
    </div>
  </div>`;
}

function settingsGroup(title: string, id: string, rows: string, preview = '', desc = ''): string {
  return `<div class="settings-group">
    <div class="group-title">${esc(title)}</div>
    ${desc ? `<div class="group-desc">${esc(desc)}</div>` : ''}
    <div class="card set-group" data-group="${id}">
      ${rows}
      ${preview}
      <div class="set-actions">
        <span class="group-msg"></span>
        <span class="spacer"></span>
        <button class="btn primary small" type="button" data-action="save-settings">保存</button>
      </div>
    </div>
  </div>`;
}

/** 该分组是否有未保存改动（与 saveSettingsGroup 的跳过规则保持一致；无改动时保存按钮置灰）。 */
function settingsGroupDirty(group: HTMLElement): boolean {
  const s = S.settings;
  if (!s) return false;
  let dirty = false;
  group.querySelectorAll<HTMLInputElement | HTMLSelectElement>('[data-key]').forEach((el) => {
    if (dirty) return;
    const key = el.dataset.key as string;
    if (el instanceof HTMLInputElement && el.type === 'checkbox') {
      if (key === 'notify_channels') {
        // F7-B3：渠道启用开关（一组同名 data-key，基线 = notify.channels 数组）
        const ch = el.dataset.channel || '';
        const on = (s.notify.channels || []).includes(ch);
        if (el.checked !== on) dirty = true;
        return;
      }
      const base = baselineFor(key, s);
      if (typeof base === 'boolean' && el.checked !== base) dirty = true;
      return;
    }
    const t = el.value.trim();
    const secret = SECRET_KEYS.has(key);
    const base = baselineFor(key, s);
    if (secret) {
      if (t !== '' && !t.includes('***') && t !== base) dirty = true;
      return;
    }
    if (typeof base === 'number') {
      if (t !== '' && Number(t) !== base) dirty = true;
    } else if (t !== String(base).trim()) {
      dirty = true;
    }
  });
  return dirty;
}

function updateSettingsDirty(group: HTMLElement | null): void {
  if (!group) return;
  const btn = group.querySelector<HTMLButtonElement>('button[data-action="save-settings"]');
  if (btn) btn.disabled = !settingsGroupDirty(group);
}

function notifyTestRow(id: NotifyChannelId): string {
  return `<div class="set-row">
    <div class="lab">测试通知</div>
    <div class="ctl"><div class="ctl-inline">
      <button class="btn small" type="button" data-action="test-notify-channel" data-channel="${id}"${S.notifyBusy ? ' disabled' : ''}>测试${esc(notifyChannelName(id))}（仅预览）</button>
      <span class="set-hint">先在本机预览，确认后才会真实发送一条测试消息。</span>
    </div></div>
  </div>`;
}

function channelCardHtml(s: SettingsData, id: NotifyChannelId, configured: boolean, body: string): string {
  const name = NOTIFY_CHANNEL_NAMES[id];
  const enabled = (s.notify.channels || []).includes(id);
  const chip = !enabled
    ? '<span class="chip gray">未启用</span>'
    : configured
      ? '<span class="chip green">已启用</span>'
      : '<span class="chip amber">已启用 · 待配置</span>';
  const open = !!S.notifyOpen[id];
  return `<div class="channel-card${open ? ' open' : ''}" data-channel-card="${id}">
    <div class="channel-head" data-action="toggle-notify-card" data-channel="${id}">
      <span class="ch-caret" aria-hidden="true">▸</span>
      <span class="ch-name">${esc(name)}</span>
      ${chip}
      <span class="ch-spacer"></span>
      <label class="switch ch-toggle" title="启用${esc(name)}" aria-label="启用${esc(name)}">
        <input type="checkbox" data-key="notify_channels" data-channel="${id}"${enabled ? ' checked' : ''}>
      </label>
    </div>
    <div class="channel-body"${open ? '' : ' hidden'}>
      ${body}
    </div>
  </div>`;
}

/** F7-B3：设置页「系统 → 软件更新」区块内容（只局部刷新 #update-block，不重绘整个设置页）。 */
function updateBlockInner(): string {
  const cur = S.appInfo?.version || S.settings?.version || '';
  const info = S.updateInfo;
  const p = S.updateProgress;
  const downloading = p?.status === 'downloading';
  const installing = S.updateInstalling || p?.status === 'ready';

  let statusHtml = '';
  if (S.updateErr) statusHtml += `<span class="update-err">检查更新失败：${esc(S.updateErr)}</span>`;
  if (info) {
    if (!info.has_update) {
      statusHtml += `<span class="set-hint">已是最新版本（v${esc(info.current_version || cur)}）</span>`;
    } else {
      statusHtml += `<span class="update-status">发现新版本 v${esc(info.latest_version)}</span>`;
      if (info.release_name) statusHtml += `<span class="set-hint">${esc(info.release_name)}</span>`;
      if (info.notes) statusHtml += `<pre class="update-notes">${esc(info.notes)}</pre>`;
    }
  }
  if (downloading && p) {
    const pct = Math.max(0, Math.min(100, Math.round(Number(p.percent) || 0)));
    statusHtml += `<div class="update-progress">
      <div class="progress"><i style="width:${pct}%"></i></div>
      <span class="set-hint">正在下载 v${esc(p.version || info?.latest_version || '')} · ${pct}% · ${esc(fmtBytes(p.downloaded))} / ${esc(fmtBytes(p.total))}</span>
    </div>`;
  } else if (installing) {
    statusHtml += `<div class="update-progress"><span class="update-status">正在安装并重启…</span></div>`;
  } else if (p?.status === 'error') {
    statusHtml += `<div class="update-progress"><span class="update-err">下载失败：${esc(p.error || '未知错误')}</span></div>`;
  }
  if (S.updateActionErr) statusHtml += `<span class="update-err">${esc(S.updateActionErr)}</span>`;

  const showDownload = !!info && info.has_update && !downloading && !installing;
  const downloadLabel = p?.status === 'error' || S.updateActionErr ? '重试下载并安装' : '下载并安装';
  return `<div class="lab">软件更新</div>
    <div class="ctl">
      <div class="ctl-inline">
        <span class="set-hint">当前版本 v${esc(cur || '—')}</span>
        <button class="btn small" type="button" data-action="check-update"${S.updateChecking ? ' disabled' : ''}>${S.updateChecking ? '检查中…' : '检查更新'}</button>
        ${showDownload ? `<button class="btn small primary" type="button" data-action="download-update">${downloadLabel}</button>` : ''}
      </div>
      ${statusHtml}
    </div>`;
}

function refreshUpdateBlock(): void {
  const el = document.getElementById('update-block');
  if (el) el.innerHTML = updateBlockInner();
}

function renderSettings(): void {
  const el = $('view-settings');
  if (!S.loaded) {
    el.innerHTML = '<div class="loading-block">正在加载设置…</div>';
    return;
  }
  const s = S.settings;
  const errBanner = S.settingsErr
    ? `<div class="error-block"><b>设置读取失败</b>${esc(S.settingsErr)}<button class="btn small" type="button" data-action="refresh-settings">重试</button></div>`
    : '';
  if (!s) {
    el.innerHTML = `${errBanner}<div class="card loading-block">设置尚未加载</div>`;
    return;
  }
  const st = S.status;
  const info = statusInfo();
  const statusText = `${info.text}${st?.heartbeat_age_seconds != null ? ` · 心跳 ${ageText()}` : ''}${st?.paused ? ' · 已暂停' : ''}`;

  // ---- 监控
  const monitorRows = `<div class="set-row">
      <div class="lab">监控状态</div>
      <div class="ctl">
        <div class="ctl-inline">
          <span class="status-badge"><i class="dot${info.cls === 'online' ? '' : ' ' + info.cls}"></i>${esc(statusText)}</span>
          <button class="btn small primary" type="button" data-action="start-monitor"${S.controlBusy ? ' disabled' : ''}>启动监控</button>
          <button class="btn small" type="button" data-action="stop-monitor"${S.controlBusy ? ' disabled' : ''}>停止监控</button>
        </div>
        <span class="set-hint">监控由 rw-agent-cli 启停，默认 dry-run 语义不变；停止不会删除已有抓拍。</span>
      </div>
    </div>
    <div class="set-row"><div class="lab">数据根</div><div class="val">${esc(s.root)}</div></div>
    <div class="set-row"><div class="lab">配置文件</div><div class="val">${esc(s.config_path)}${s.config_loaded ? '' : ''}</div></div>
    ${inputRow('摄像头编号', 'camera_index', 'number', s.camera.index, { narrow: true, hint: '本机摄像头序号，0 通常是第一个' })}
    ${inputRow('摄像头来源', 'camera_source', 'text', s.camera.source ?? '', { placeholder: '留空 = 使用上面的编号；可填 rtsp:// 或本地视频路径', hint: '网络摄像头地址可能含密码，显示时已脱敏；留空保存会清除自定义来源' })}
  `;

  // ---- 通知（F7-B3：4 张渠道卡片 + 多渠道并行）
  const enabledChs = s.notify.channels || [];
  const chText = enabledChs.length ? enabledChs.map(notifyChannelName).join('、') : '未启用任何渠道';
  const previewHtml = S.notifyPreview
    ? `<pre class="preview-block">${esc(
        (S.notifyPreview.sent ? '【真实发送】' : '【预览，不联网】') +
          `渠道：${notifyChannelName(S.notifyPreview.channel)}\n${S.notifyPreview.output}${S.notifyPreview.error ? '\n错误：' + S.notifyPreview.error : ''}`,
      )}</pre>`
    : '';
  const previewActions = S.notifyPreview?.ok && !S.notifyPreview.sent
    ? `<div class="set-row"><div class="lab">确认发送</div><div class="ctl"><div class="ctl-inline"><button class="btn small primary" type="button" data-action="notify-confirm-send"${S.notifyBusy ? ' disabled' : ''}>确认发送测试通知</button><span class="set-hint">预览已通过；确认后会真正联网发送一条测试消息。</span></div></div></div>`
    : '';
  const wecomBody = `<div class="set-row">
      <div class="lab">Webhook URL</div>
      <div class="ctl">
        <span class="val">${s.notify.wecom_bot.webhook_set ? esc(s.notify.wecom_bot.webhook_masked) : '未设置'}</span>
        <div class="ctl-inline"><input type="text" data-key="notify_wecom_webhook" value="" placeholder="${esc(s.notify.wecom_bot.webhook_set ? s.notify.wecom_bot.webhook_masked : '未设置')}" autocomplete="off"></div>
        <span class="set-hint">凭据只显示掩码；留空或保持掩码不会覆盖已有值。</span>
        <small class="field-err" data-err-for="notify_wecom_webhook"></small>
      </div>
    </div>
    ${checkboxRow('事件推送', 'notify_wecom_events', s.notify.wecom_bot.events, '有事件时推送；陌生人第 3 次出现追加身份标记提醒')}
    ${checkboxRow('发送录像', 'notify_wecom_send_video', s.notify.wecom_bot.send_video, '推送时附带事件录像（受大小上限限制）')}
    ${notifyTestRow('wecom_bot')}`;
  const webhookBody = `<div class="set-row">
      <div class="lab">Webhook URL</div>
      <div class="ctl">
        <span class="val">${s.notify.webhook.url_set ? esc(s.notify.webhook.url_masked) : '未设置'}</span>
        <div class="ctl-inline"><input type="text" data-key="notify_webhook_url" value="" placeholder="${esc(s.notify.webhook.url_set ? s.notify.webhook.url_masked : '未设置')}" autocomplete="off"></div>
        <span class="set-hint">以 POST JSON 推送到该地址；凭据只显示掩码，留空不会覆盖已有值。</span>
        <small class="field-err" data-err-for="notify_webhook_url"></small>
      </div>
    </div>
    ${checkboxRow('事件推送', 'notify_webhook_events', s.notify.webhook.events, '有事件时推送通知')}
    ${checkboxRow('每日摘要', 'notify_webhook_digest', s.notify.webhook.digest, '每天汇总一次当天的进出情况')}
    ${notifyTestRow('webhook')}`;
  const wxpusherBody = `<div class="set-row">
      <div class="lab">AppToken</div>
      <div class="ctl">
        <span class="val">${s.notify.wxpusher.app_token_set ? esc(s.notify.wxpusher.app_token_masked) : '未设置'}</span>
        <div class="ctl-inline"><input type="text" data-key="notify_wxpusher_app_token" value="" placeholder="${esc(s.notify.wxpusher.app_token_set ? s.notify.wxpusher.app_token_masked : '未设置')}" autocomplete="off"></div>
        <span class="set-hint">凭据只显示掩码；留空或保持掩码不会覆盖已有值。</span>
        <small class="field-err" data-err-for="notify_wxpusher_app_token"></small>
      </div>
    </div>
    ${inputRow('UID', 'notify_wxpusher_uid', 'text', s.notify.wxpusher.uid ?? '', { placeholder: '接收人的 UID（可留空，稍后填写）', hint: '回显已保存的 UID；多个 UID 以英文逗号分隔' })}
    ${checkboxRow('事件推送', 'notify_wxpusher_events', s.notify.wxpusher.events, '有事件时推送通知')}
    ${checkboxRow('每日摘要', 'notify_wxpusher_digest', s.notify.wxpusher.digest, '每天汇总一次当天的进出情况')}
    ${notifyTestRow('wxpusher')}`;
  const serverchanBody = `<div class="set-row">
      <div class="lab">SendKey</div>
      <div class="ctl">
        <span class="val">${s.notify.serverchan.sendkey_set ? esc(s.notify.serverchan.sendkey_masked) : '未设置'}</span>
        <div class="ctl-inline"><input type="text" data-key="notify_serverchan_sendkey" value="" placeholder="${esc(s.notify.serverchan.sendkey_set ? s.notify.serverchan.sendkey_masked : '未设置')}" autocomplete="off"></div>
        <span class="set-hint">凭据只显示掩码；留空或保持掩码不会覆盖已有值。</span>
        <small class="field-err" data-err-for="notify_serverchan_sendkey"></small>
      </div>
    </div>
    ${checkboxRow('事件推送', 'notify_serverchan_events', s.notify.serverchan.events, '有事件时推送通知')}
    ${checkboxRow('每日摘要', 'notify_serverchan_digest', s.notify.serverchan.digest, '每天汇总一次当天的进出情况')}
    ${notifyTestRow('serverchan')}`;
  const notifyRows = `<div class="set-row"><div class="lab">生效渠道</div><div class="val">${esc(chText)}</div></div>
    <div class="channel-list">
      ${channelCardHtml(s, 'wecom_bot', !!s.notify.wecom_bot.webhook_set, wecomBody)}
      ${channelCardHtml(s, 'webhook', !!s.notify.webhook.url_set, webhookBody)}
      ${channelCardHtml(s, 'wxpusher', !!(s.notify.wxpusher.app_token_set && (s.notify.wxpusher.uid || '').trim()), wxpusherBody)}
      ${channelCardHtml(s, 'serverchan', !!s.notify.serverchan.sendkey_set, serverchanBody)}
    </div>
    ${previewActions}
  `;

  // ---- 人物与识别
  const visionRows = `
    ${checkboxRow('暗光增强', 'vision_low_light_enabled', s.vision.low_light_enabled, '低光时自动提亮 / CLAHE 后再识别')}
    ${inputRow('高阈值', 'vision_threshold_high', 'number', s.vision.threshold_high, { step: '0.01', narrow: true, hint: '0.01–0.99，越大越严格' })}
    ${inputRow('低阈值', 'vision_threshold_low', 'number', s.vision.threshold_low, { step: '0.01', narrow: true, hint: '0.01–0.99，不能大于高阈值' })}
    ${inputRow('聚类阈值', 'vision_threshold_cluster', 'number', s.vision.threshold_cluster, { step: '0.01', narrow: true, hint: '0.01–0.99，同一陌生人的归并门槛' })}
    ${inputRow('陌生人提醒次数', 'vision_prompt_after_hits', 'number', s.vision.prompt_after_hits, { narrow: true, hint: '同一陌生人累计出现这么多次后提醒标记身份' })}
  `;

  // ---- 存储与录像
  const recordRows = `
    ${inputRow('抓拍保留天数', 'snapshot_keep_days', 'number', s.snapshot.keep_days, { narrow: true, hint: '1–365 天' })}
    ${inputRow('容量上限（GB）', 'storage_max_total_gb', 'number', s.storage.max_total_gb, { step: '0.5', narrow: true, hint: '1–1000 GB，超出后按最旧优先清理' })}
    ${inputRow('预录秒数', 'record_pre_roll_seconds', 'number', s.record.pre_roll_seconds, { narrow: true, hint: '0–30 秒，把触发前的画面也录进去' })}
    ${inputRow('单段最长录像（秒）', 'record_max_seconds', 'number', s.record.max_seconds, { narrow: true, hint: '10–600 秒' })}
  `;

  // ---- 声音
  const voiceRows = `
    ${checkboxRow('语音播报', 'voice_enabled', s.voice.enabled, '现场有人进入时用系统 SAPI 语音提示')}
    ${inputRow('播报文案', 'voice_text', 'text', s.voice.text, { hint: '1–200 个字符' })}
    ${inputRow('冷却时间（秒）', 'voice_cooldown_seconds', 'number', s.voice.cooldown_seconds, { narrow: true, hint: '同一人 0–600 秒内只播一次' })}
    ${inputRow('播报音量（0–100）', 'voice_volume_pct', 'number', Math.round(s.voice.volume * 100), { narrow: true, hint: '0–100；只调语音播报本身的大小，不改系统音量' })}
    ${selectRow('音量模式', 'voice_volume_mode', s.voice.volume_mode, [
      ['off', 'off · 不改系统音量'],
      ['session', 'session · 只调本程序音量'],
      ['master', 'master · 调整系统主音量'],
    ], 'off 不碰系统音量；session / master 的完整效果依赖 rw-aux 实现。')}
  `;

  // ---- 系统
  const auto = S.autostart;
  const autoLabel = S.autostartBusy
    ? '处理中…'
    : !auto
      ? '读取中…'
      : !auto.ok
        ? '读取失败'
        : auto.enabled
          ? '已开启（点击关闭）'
          : '已关闭（点击开启）';
  const autoHint = auto?.error ? `错误：${auto.error}` : auto?.ok ? `当前用户启动项（${auto.key || 'HKCU Run'}）` : auto?.message || '';
  const hb = s.heartbeat;
  const hbLastRow = hb.last_ping_at
    ? `<div class="set-row">
        <div class="lab">外部心跳上次上报</div>
        <div class="ctl">
          <span class="val">${hb.last_ping_ok ? '成功' : '失败'} · ${esc(fmtIsoLocal(hb.last_ping_at))}</span>
          ${hb.last_ping_error ? `<small class="field-err">${esc(hb.last_ping_error)}</small>` : ''}
        </div>
      </div>`
    : '';
  const watchdogText = auto && auto.ok
    ? `${auto.watchdog_enabled ? '看门狗：已启用' : '看门狗：未启用'}${auto.watchdog_error ? ` · ${auto.watchdog_error}` : ''}`
    : '';
  const systemRows = `<div class="set-row">
      <div class="lab">外部心跳上报（可选）</div>
      <div class="ctl">
        <span class="val">${hb.url_set ? esc(hb.url_masked) : '未设置'}</span>
        <div class="ctl-inline"><input type="text" data-key="monitor_heartbeat_url" value="" placeholder="${esc(hb.url_set ? hb.url_masked : 'https://hc-ping.com/<uuid>')}" autocomplete="off"></div>
        <span class="set-hint">URL 可能含 token，只显示掩码；留空或保持掩码不会覆盖已有值。</span>
        <small class="field-err" data-err-for="monitor_heartbeat_url"></small>
      </div>
    </div>
    <div class="set-note">本地运行心跳每 1 秒自动刷新，用于界面在线判定（已生效，无需配置）。配置外部 URL 后，guardian 每 N 分钟向该地址发送一次 GET 请求用于外部报活（如 healthchecks.io）；留空关闭。</div>
    ${inputRow('心跳间隔（分钟）', 'heartbeat_interval_minutes', 'number', hb.interval_minutes, { narrow: true, hint: '1–1440 分钟' })}
    ${hbLastRow}
    <div class="set-row">
      <div class="lab">开机自启与崩溃守护</div>
      <div class="ctl">
        <div class="ctl-inline">
          <button class="btn small${auto?.ok && auto.enabled ? ' primary' : ''}" type="button" data-action="toggle-autostart"${S.autostartBusy ? ' disabled' : ''}>${esc(autoLabel)}</button>
          <span class="set-hint">${esc(autoHint)}</span>
        </div>
        ${watchdogText ? `<span class="set-hint">${esc(watchdogText)}</span>` : ''}
      </div>
    </div>
    <div class="set-note">登录后自动启动监控；计划任务每 5 分钟检查 guardian，异常退出自动拉起（用户主动停止除外）。</div>
    <div class="set-row">
      <div class="lab">使用指导</div>
      <div class="ctl"><div class="ctl-inline">
        <button class="btn small" type="button" data-action="open-wizard">重新打开使用指导</button>
        <span class="set-hint">重新查看摄像头、微信通知与本人识别的设置步骤。</span>
      </div></div>
    </div>
    <div class="set-row update-row" id="update-block">${updateBlockInner()}</div>
    <div class="set-row"><div class="lab">版本</div><div class="val">room-watch ${esc(s.version)}</div></div>
  `;

  el.innerHTML = `${errBanner}<div class="settings-wrap">
    ${settingsGroup('监控', 'monitor', monitorRows, '', '监控进程启停，以及摄像头与数据根位置。')}
    ${settingsGroup('通知', 'notify', notifyRows, previewHtml, '可同时启用多个推送渠道；凭据只显示掩码，留空不会覆盖已有值。')}
    ${settingsGroup('人物与识别', 'vision', visionRows, '', '识别阈值、暗光增强与陌生人提醒频率。')}
    ${settingsGroup('存储与录像', 'record', recordRows, '', '抓拍保留天数、容量上限与录像时长。')}
    ${settingsGroup('声音', 'voice', voiceRows, '', '现场语音播报的开关、文案与音量。')}
    ${settingsGroup('系统', 'system', systemRows, '', '心跳、开机自启、使用指导与软件更新。')}
  </div>`;
  el.querySelectorAll<HTMLElement>('.set-group').forEach((g) => updateSettingsDirty(g));
}

function liveValidateInput(el: HTMLInputElement | HTMLSelectElement): void {
  const key = el.dataset.key;
  if (!key || !S.settings) return;
  const errEl = el.closest('.ctl')?.querySelector<HTMLElement>(`[data-err-for="${key}"]`) || null;
  if (el instanceof HTMLInputElement && el.type === 'checkbox') {
    if (errEl) errEl.textContent = '';
    return;
  }
  const msg = localValidate(key, el.value);
  if (errEl) errEl.textContent = msg;
  el.classList.toggle('bad', !!msg);
}

async function saveSettingsGroup(btn: HTMLElement): Promise<void> {
  const s = S.settings;
  if (!s) return;
  const group = btn.closest('.set-group') as HTMLElement | null;
  if (!group) return;
  group.querySelectorAll<HTMLElement>('.field-err').forEach((e) => (e.textContent = ''));
  group.querySelectorAll<HTMLElement>('input.bad,select.bad').forEach((e) => e.classList.remove('bad'));
  const msgEl = group.querySelector<HTMLElement>('.group-msg');
  if (msgEl) {
    msgEl.textContent = '';
    msgEl.classList.remove('err');
  }
  const patch: Record<string, unknown> = {};
  let hasErr = false;
  group.querySelectorAll<HTMLInputElement | HTMLSelectElement>('[data-key]').forEach((el) => {
    const key = el.dataset.key as string;
    if (el instanceof HTMLInputElement && el.type === 'checkbox') {
      if (key === 'notify_channels') return; // 统一在循环后汇总
      const base = baselineFor(key, s);
      if (typeof base === 'boolean' && el.checked !== base) patch[key] = el.checked;
      return;
    }
    const raw = el.value;
    const secret = SECRET_KEYS.has(key);
    if (secret) {
      const t = raw.trim();
      if (t === '' || t.includes('***') || t === baselineFor(key, s)) return;
    } else {
      const base = baselineFor(key, s);
      const trimmed = raw.trim();
      if (typeof base === 'number') {
        if (trimmed !== '' && Number(trimmed) === base) return;
      } else if (trimmed === String(base).trim()) {
        return;
      }
    }
    const msg = localValidate(key, raw);
    if (msg) {
      const errEl = group.querySelector<HTMLElement>(`[data-err-for="${key}"]`);
      if (errEl) errEl.textContent = msg;
      el.classList.add('bad');
      hasErr = true;
      return;
    }
    if (key === 'voice_volume_pct') {
      // UI 用 0–100 整数，配置存 0.0–1.0（voice.volume），后端字段名 voice_volume
      patch['voice_volume'] = Number(raw.trim()) / 100;
    } else {
      patch[key] = parseSettingValue(key, raw);
    }
  });
  if (hasErr) return;
  // F7-B3：通知渠道集合（空数组也发送，表示全禁）
  if (group.dataset.group === 'notify') {
    const toggles = group.querySelectorAll<HTMLInputElement>('input[type="checkbox"][data-key="notify_channels"]');
    if (toggles.length > 0) {
      const next = NOTIFY_CHANNEL_IDS.filter((id) => {
        const el = group.querySelector<HTMLInputElement>(
          `input[type="checkbox"][data-key="notify_channels"][data-channel="${id}"]`,
        );
        return !!(el && el.checked);
      });
      const base = (s.notify.channels || []).filter((c) => (NOTIFY_CHANNEL_IDS as string[]).includes(c));
      const same = next.length === base.length && next.every((id) => base.includes(id));
      if (!same) patch['notify_channels'] = next;
    }
  }
  if (Object.keys(patch).length === 0) {
    toast('没有需要保存的修改');
    return;
  }
  btn.setAttribute('disabled', '');
  try {
    const updated = await invoke<SettingsData>('save_settings', { req: patch });
    S.settings = updated;
    S.settingsErr = '';
    renderSettings();
    toast('设置已保存');
  } catch (e) {
    if (msgEl) {
      msgEl.textContent = String(e);
      msgEl.classList.add('err');
    }
    toast(`保存失败：${String(e)}`);
    btn.removeAttribute('disabled');
  }
}

async function loadSettings(): Promise<void> {
  try {
    S.settings = await invoke<SettingsData>('get_settings');
    S.settingsErr = '';
  } catch (e) {
    S.settingsErr = String(e);
  }
  renderSettings();
}

async function loadAutostart(): Promise<void> {
  S.autostartBusy = true;
  renderSettings();
  try {
    S.autostart = await invoke<AutostartResult>('autostart_status');
  } catch (e) {
    S.autostart = { ok: false, enabled: false, message: '读取开机自启失败', error: String(e) };
  } finally {
    S.autostartBusy = false;
    renderSettings();
  }
}

async function doMonitorControl(action: 'start_monitor' | 'stop_monitor'): Promise<void> {
  if (S.controlBusy) return;
  S.controlBusy = true;
  renderSettings();
  try {
    const res = await invoke<ControlResult>(action);
    toast(res.ok ? res.message : `操作失败：${res.error || res.message}`);
    await pollStatus();
  } catch (e) {
    toast(`操作失败：${String(e)}`);
  } finally {
    S.controlBusy = false;
    renderSettings();
  }
}

async function doTestNotify(send: boolean, channelOverride?: string): Promise<void> {
  if (S.notifyBusy) return;
  const fallback = S.notifyPreview?.channel || S.settings?.notify.channels?.[0] || S.settings?.notify.channel || 'wecom_bot';
  const channel = send ? (channelOverride || fallback) : (channelOverride || fallback);
  S.notifyBusy = true;
  renderSettings();
  try {
    const res = await invoke<NotifyTestResult>('test_notify', { channel, send });
    S.notifyPreview = res;
    if (send) toast(res.ok ? '测试通知已发送' : `发送失败：${res.error || '未知错误'}`);
    else if (!res.ok) toast(`预览失败：${res.error || '未知错误'}`);
  } catch (e) {
    S.notifyPreview = { ok: false, channel, sent: send, output: '', error: String(e) };
    toast(`测试通知失败：${String(e)}`);
  } finally {
    S.notifyBusy = false;
    renderSettings();
  }
}

async function doToggleAutostart(): Promise<void> {
  if (S.autostartBusy) return;
  const cur = !!(S.autostart && S.autostart.ok && S.autostart.enabled);
  const target = !cur;
  const ok = await askConfirm(
    target ? '开启开机自启' : '关闭开机自启',
    target
      ? '将在当前用户启动项（HKCU\\...\\Run）写入 room-watch 自启命令，登录 Windows 后自动启动。'
      : '将从当前用户启动项中移除 room-watch 自启命令，不影响正在运行的监控。',
    target ? '确认开启' : '确认关闭',
  );
  if (!ok) return;
  S.autostartBusy = true;
  renderSettings();
  try {
    const res = await invoke<AutostartResult>('set_autostart', { enable: target });
    S.autostart = res;
    toast(res.ok ? res.message : `操作失败：${res.error || res.message}`);
  } catch (e) {
    toast(`操作失败：${String(e)}`);
  } finally {
    S.autostartBusy = false;
    renderSettings();
  }
}

// ---------------------------------------------------------------- F7-B3：应用内更新

let updateUnlisten: (() => void) | null = null;
let updatePollTimer: number | undefined;
let updateInstallStarted = false;

function stopUpdatePolling(): void {
  if (updatePollTimer !== undefined) {
    window.clearInterval(updatePollTimer);
    updatePollTimer = undefined;
  }
}

async function attachUpdateListener(): Promise<void> {
  if (updateUnlisten) return;
  try {
    updateUnlisten = await listen<UpdateProgress>('update-progress', (ev) => {
      applyUpdateProgress(ev.payload);
    });
  } catch {
    updateUnlisten = null; // 非 Tauri 环境 / 权限缺失：靠 400ms 轮询兜底
  }
}

function applyUpdateProgress(p: UpdateProgress | null | undefined): void {
  if (!p) return;
  S.updateProgress = p;
  refreshUpdateBlock();
  if (p.status === 'ready') {
    stopUpdatePolling();
    void installUpdateOnce();
  } else if (p.status === 'error') {
    stopUpdatePolling();
  }
}

async function pollUpdateProgress(): Promise<void> {
  try {
    const p = await invoke<UpdateProgress>('get_update_progress');
    if (!p) return;
    // 下载线程刚启动时后端可能仍报 idle，避免把本地的「下载中」状态冲掉
    if (p.status === 'idle' && S.updateProgress && S.updateProgress.status !== 'idle') return;
    if (S.updateProgress && p.status === S.updateProgress.status && p.downloaded === S.updateProgress.downloaded) return;
    applyUpdateProgress(p);
  } catch {
    /* 轮询失败忽略，等下一次 */
  }
}

function startUpdatePolling(): void {
  stopUpdatePolling();
  updatePollTimer = window.setInterval(() => {
    void pollUpdateProgress();
  }, 400);
}

async function installUpdateOnce(): Promise<void> {
  if (updateInstallStarted) return;
  updateInstallStarted = true;
  S.updateInstalling = true;
  S.updateActionErr = '';
  refreshUpdateBlock();
  try {
    await invoke('install_update');
    stopUpdatePolling();
    // 后端写 marker → 拉起安装器 → 800ms 后退出进程；界面保持「正在安装并重启…」
  } catch (e) {
    updateInstallStarted = false;
    S.updateInstalling = false;
    S.updateActionErr = `安装失败：${String(e)}`;
    S.updateProgress = {
      status: 'error',
      version: S.updateProgress?.version || S.updateInfo?.latest_version || '',
      downloaded: S.updateProgress?.downloaded || 0,
      total: S.updateProgress?.total || 0,
      percent: S.updateProgress?.percent || 0,
      path: S.updateProgress?.path || '',
      error: String(e),
    };
    refreshUpdateBlock();
  }
}

async function doCheckUpdate(manual: boolean): Promise<void> {
  if (S.updateChecking) return;
  if (!manual && S.selftest) return;
  if (manual) {
    S.updateChecking = true;
    S.updateErr = '';
    refreshUpdateBlock();
  }
  try {
    const info = await invoke<UpdateInfo>('check_update');
    S.updateInfo = info;
    if (manual) S.updateErr = '';
    if (info.has_update) {
      if (!manual) {
        S.updateDot = true;
        syncNavDot();
        toast(`发现新版本 v${info.latest_version}，可在「设置 → 系统」中更新`);
      }
    } else if (manual) {
      S.updateDot = false;
      syncNavDot();
    }
  } catch (e) {
    if (manual) S.updateErr = String(e);
    else console.warn('check_update failed', e);
  } finally {
    S.updateChecking = false;
    refreshUpdateBlock();
  }
}

async function doDownloadUpdate(): Promise<void> {
  const info = S.updateInfo;
  if (!info || !info.has_update) return;
  if (S.updateProgress?.status === 'downloading' || S.updateInstalling) return;
  const ok = await askConfirm(
    '下载并安装更新',
    `将下载 v${info.latest_version} 安装包${info.asset_size ? `（${fmtBytes(info.asset_size)}）` : ''}，下载完成后自动静默安装并重启应用；重启后监控会自动恢复。`,
    '下载并安装',
  );
  if (!ok) return;
  S.updateActionErr = '';
  updateInstallStarted = false;
  S.updateInstalling = false;
  S.updateProgress = {
    status: 'downloading',
    version: info.latest_version,
    downloaded: 0,
    total: info.asset_size || 0,
    percent: 0,
    path: '',
    error: null,
  };
  refreshUpdateBlock();
  await attachUpdateListener();
  startUpdatePolling();
  try {
    // 后端 download_update 标注 rename_all="snake_case"（与 enroll_owner 一致），参数名必须 snake_case
    await invoke('download_update', {
      asset_url: info.asset_url,
      asset_name: info.asset_name,
      version: info.latest_version,
    });
  } catch (e) {
    stopUpdatePolling();
    S.updateProgress = { ...S.updateProgress, status: 'error', error: String(e) };
    refreshUpdateBlock();
  }
}

// ---------------------------------------------------------------- F7-B3：监控自动恢复

async function maybeAutoResumeMonitor(): Promise<void> {
  if (S.selftest || S.autoResumeTried) return;
  S.autoResumeTried = true;
  const st = S.status;
  const onboarded = !!(S.settings && S.settings.ui && S.settings.ui.onboarded);
  if (!st || st.desired_running !== true || st.online || !onboarded) return;
  try {
    const res = await invoke<ControlResult>('start_monitor');
    if (res.ok) {
      toast('已自动恢复监控');
      S.status = await invoke<StatusPayload>('get_status').catch(() => S.status);
      if (S.status) S.statusErr = S.status.error || '';
      updateStatusUI();
      await refreshData();
    } else {
      toast(`自动恢复监控失败：${res.error || res.message || '未知错误'}`);
    }
  } catch (e) {
    toast(`自动恢复监控失败：${String(e)}`);
  }
}

// ---------------------------------------------------------------- onboarding wizard (F2a)

const WIZARD_STEPS: Array<{ title: string; sub: string; label: string }> = [
  {
    title: '欢迎使用 room-watch',
    sub: '先花一分钟完成基础设置，之后它会在后台安静地看着房间。',
    label: '欢迎',
  },
  {
    title: '选择摄像头',
    sub: '选一个能拍到房间入口的摄像头，并测试画面是否正常。',
    label: '摄像头',
  },
  {
    title: '企业微信通知',
    sub: '有人进入时，通过企业微信群机器人通知您。',
    label: '通知',
  },
  {
    title: '本人识别',
    sub: '注册您的面孔，之后能认出您本人，也能区分访客。',
    label: '本人识别',
  },
  {
    title: '完成设置',
    sub: '确认刚才的选择，然后就可以开始监控了。',
    label: '完成',
  },
];

type WizardState = {
  open: boolean;
  step: number;
  editMode: boolean;
  busy: boolean;
  finishBusy: boolean;
  changed: boolean;
  error: string;
  camsLoaded: boolean;
  camsLoading: boolean;
  cams: string[];
  camsErr: string;
  cameraIndex: number;
  cameraSource: string;
  rtspTouched: boolean;
  probeBusy: boolean;
  probePath: string;
  probeMsg: string;
  probeErr: string;
  webhook: string;
  notifyBusy: boolean;
  notifyPreview: NotifyTestResult | null;
  notifyMsg: string;
  notifyErr: string;
  ownerName: string;
  ownerPath: string;
  ownerImgInput: string;
  ownerBusy: boolean;
  ownerMsg: string;
  ownerErr: string;
  ownerRegistered: boolean;
  ownerTemplates: number;
  startAfter: boolean;
};

function emptyWizard(editMode: boolean): WizardState {
  return {
    open: true,
    step: 0,
    editMode,
    busy: false,
    finishBusy: false,
    changed: false,
    error: '',
    camsLoaded: false,
    camsLoading: false,
    cams: [],
    camsErr: '',
    cameraIndex: S.settings?.camera.index ?? 0,
    cameraSource: '',
    rtspTouched: false,
    probeBusy: false,
    probePath: '',
    probeMsg: '',
    probeErr: '',
    webhook: '',
    notifyBusy: false,
    notifyPreview: null,
    notifyMsg: '',
    notifyErr: '',
    ownerName: '本人',
    ownerPath: '',
    ownerImgInput: '',
    ownerBusy: false,
    ownerMsg: '',
    ownerErr: '',
    ownerRegistered: false,
    ownerTemplates: 0,
    startAfter: true,
  };
}

let W: WizardState = emptyWizard(false);

function previewSrc(path: string): string {
  const base = src(path);
  if (!base) return '';
  return `${base}${base.includes('?') ? '&' : '?'}t=${Date.now()}`;
}

function openWizard(editMode: boolean): void {
  W = emptyWizard(editMode);
  $('wizard').hidden = false;
  renderWizard();
}

function closeWizard(): void {
  W.open = false;
  $('wizard').hidden = true;
  $('wizard-steps').innerHTML = '';
  $('wizard-body').innerHTML = '';
  $('wizard-foot').innerHTML = '';
}

function wizardStepsHtml(): string {
  return WIZARD_STEPS.map((s, i) => {
    const cls = i < W.step ? 'done' : i === W.step ? 'cur' : '';
    const dot = i < W.step ? '✓' : String(i + 1);
    return `<div class="wz-step ${cls}"><span class="wz-dot">${dot}</span><span>${esc(s.label)}</span></div>`;
  }).join('');
}

function wizardWelcomeBody(): string {
  return `<div class="wz-points">
    <div class="wz-point"><b>隐私</b><span>画面与人脸只在本机处理，不上传云端。</span></div>
    <div class="wz-point"><b>摄像头</b><span>选择房间里的摄像头，测试画面是否正常。</span></div>
    <div class="wz-point"><b>微信通知</b><span>有人进入时通过企业微信群通知您，可先跳过。</span></div>
    <div class="wz-point"><b>本人识别</b><span>注册您的面孔，认出本人与访客，可先跳过。</span></div>
  </div>
  <p class="muted">接下来大约 1 分钟：摄像头 → 通知 → 本人识别 → 完成。每一步都可以跳过，之后在设置里随时修改。</p>`;
}

function wizardCameraBody(): string {
  let camBlock = '';
  if (W.camsLoading) {
    camBlock = '<div class="wz-note">正在查找摄像头…</div>';
  } else if (W.camsErr) {
    camBlock = `<div class="wz-err">无法获取摄像头列表：${esc(W.camsErr)}</div>
      <div class="btn-row"><button class="btn small" type="button" data-action="wizard-reload-cams">重试</button></div>`;
  } else if (W.cams.length === 0) {
    camBlock =
      '<div class="wz-err">没有发现摄像头。请确认摄像头已连接或被其他程序独占占用，也可以展开下面的网络摄像头（RTSP）地址，或先跳过。</div>';
  } else {
    const opts = W.cams
      .map(
        (n, i) =>
          `<option value="${i}"${i === W.cameraIndex ? ' selected' : ''}>设备 ${i} · ${esc(n)}</option>`,
      )
      .join('');
    camBlock = `<label class="form-row"><span>视频设备</span><select data-wkey="cameraIndex">${opts}</select></label>
      <div class="btn-row">
        <button class="btn" type="button" data-action="wizard-probe"${W.probeBusy ? ' disabled' : ''}>${W.probeBusy ? '正在抓拍…' : '测试画面'}</button>
        <span class="set-hint">只是抓 1 帧预览，不会开始录像。</span>
      </div>`;
  }
  const preview = W.probePath
    ? `<div class="wz-preview"><img src="${esc(previewSrc(W.probePath))}" alt="摄像头预览" data-fallback></div>
       <div class="wz-ok">画面正常</div>`
    : '';
  const probeErr = W.probeErr
    ? `<div class="wz-err">抓拍失败：${esc(W.probeErr)}。可尝试其他设备编号；如果提示设备被占用，请先关闭正在使用摄像头的程序。</div>`
    : '';
  return `${camBlock}
    <details class="wz-rtsp"${W.rtspTouched && W.cameraSource ? ' open' : ''}>
      <summary>网络摄像头（RTSP）</summary>
      <label class="form-row"><span>RTSP 地址（可选）</span>
        <input type="text" data-wkey="rtsp" value="${esc(W.cameraSource)}" placeholder="rtsp://用户名:密码@192.168.1.64:554/Streaming/Channels/101" autocomplete="off">
      </label>
      <p class="muted">填写后监控会优先使用该地址；含密码的地址建议稍后在设置页修改（此处保存会明文写入本机配置文件）。</p>
    </details>
    ${probeErr}
    ${preview}
    ${W.probeMsg ? `<div class="wz-ok">${esc(W.probeMsg)}</div>` : ''}
    ${W.error ? `<div class="wz-err">${esc(W.error)}</div>` : ''}`;
}

function wizardNotifyBody(): string {
  const configured = !!S.settings?.notify.wecom_bot.webhook_set;
  const masked = S.settings?.notify.wecom_bot.webhook_masked || '';
  const placeholder = configured
    ? '已配置，留空保持不变；输入新地址可替换'
    : 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=...';
  let preview = '';
  if (W.notifyPreview) {
    const p = W.notifyPreview;
    const head = p.sent ? '【真实发送】' : '【预览，不联网】';
    preview = `<pre class="preview-block wz-preview-block">${esc(
      `${head}渠道：${p.channel}\n${p.output || ''}${p.error ? '\n错误：' + p.error : ''}`,
    )}</pre>`;
  }
  const confirmBtn =
    W.notifyPreview && W.notifyPreview.ok && !W.notifyPreview.sent
      ? `<button class="btn primary" type="button" data-action="wizard-notify-confirm"${W.notifyBusy ? ' disabled' : ''}>确认发送到企业微信群</button>`
      : '';
  return `<label class="form-row"><span>企业微信 Webhook</span>
      <input type="text" data-wkey="webhook" value="${esc(W.webhook)}" placeholder="${esc(placeholder)}" autocomplete="off">
      <span class="set-hint">${
        configured
          ? `已配置：${esc(masked)}（留空保持不变）`
          : '在企业微信群添加「群机器人」后复制 Webhook 地址填入；也可以先跳过，稍后在设置页填写。'
      }</span>
    </label>
    <div class="btn-row">
      <button class="btn" type="button" data-action="wizard-notify-test"${W.notifyBusy ? ' disabled' : ''}>${W.notifyBusy ? '测试中…' : '测试发送'}</button>
      ${confirmBtn}
    </div>
    <p class="muted">「测试发送」先在本机生成预览，确认后才会真正发送一条测试消息到企业微信群。</p>
    ${W.notifyMsg ? `<div class="wz-ok">${esc(W.notifyMsg)}</div>` : ''}
    ${W.notifyErr ? `<div class="wz-err">${esc(W.notifyErr)}</div>` : ''}
    ${preview}
    ${W.error ? `<div class="wz-err">${esc(W.error)}</div>` : ''}`;
}

function wizardOwnerBody(): string {
  const camName = W.cams[W.cameraIndex];
  const camLabel = `设备 ${W.cameraIndex}${camName ? ' · ' + camName : ''}`;
  const preview = W.ownerPath
    ? `<div class="wz-preview"><img src="${esc(previewSrc(W.ownerPath))}" alt="本人抓拍" data-fallback></div>`
    : '';
  return `<label class="form-row"><span>称呼</span>
      <input type="text" data-wkey="ownerName" value="${esc(W.ownerName)}" maxlength="32" placeholder="例如：本人" autocomplete="off">
    </label>
    <div class="btn-row">
      <button class="btn" type="button" data-action="wizard-owner-shot"${W.ownerBusy ? ' disabled' : ''}>用摄像头拍一张（${esc(camLabel)}）</button>
      ${
        W.ownerPath
          ? `<button class="btn primary" type="button" data-action="wizard-owner-enroll-cam"${W.ownerBusy ? ' disabled' : ''}>用这张照片注册</button>`
          : ''
      }
    </div>
    ${preview}
    <div class="wz-sep">或者从文件注册</div>
    <div class="form-row"><span>图片文件路径</span>
      <div class="ctl-inline">
        <input type="text" data-wkey="ownerImgInput" value="${esc(W.ownerImgInput)}" placeholder="例如：C:/Users/您的用户名/Pictures/me.jpg" autocomplete="off">
        <button class="btn" type="button" data-action="wizard-owner-enroll-file"${W.ownerBusy ? ' disabled' : ''}>用文件注册</button>
      </div>
      <span class="set-hint">支持 jpg / jpeg / png，建议用光线均匀、正脸清晰的照片。</span>
    </div>
    ${W.ownerMsg ? `<div class="wz-ok">${esc(W.ownerMsg)}</div>` : ''}
    ${W.ownerErr ? `<div class="wz-err">${esc(W.ownerErr)}</div>` : ''}
    <p class="muted">可跳过：以后也可以用命令行 <code>rw-vision-cli enroll --kind owner</code> 补充注册。</p>
    ${W.error ? `<div class="wz-err">${esc(W.error)}</div>` : ''}`;
}

function wizardFinishBody(): string {
  const camName = W.cams[W.cameraIndex];
  const camText = `设备 ${W.cameraIndex}${camName ? ' · ' + camName : ''}${W.cameraSource.trim() ? '（已填写 RTSP 地址）' : ''}`;
  const notifyText = S.settings?.notify.wecom_bot.webhook_set
    ? '企业微信通知已配置'
    : '未配置（可稍后在设置页填写）';
  const ownerText = W.ownerRegistered
    ? `已注册（模板数 ${W.ownerTemplates}）`
    : '未注册（可稍后用 rw-vision-cli enroll 补）';
  return `<dl class="kv wz-summary">
      <dt>摄像头</dt><dd>${esc(camText)}</dd>
      <dt>通知</dt><dd>${esc(notifyText)}</dd>
      <dt>本人识别</dt><dd>${esc(ownerText)}</dd>
    </dl>
    <label class="switch wz-check"><input type="checkbox" data-wkey="startAfter"${W.startAfter ? ' checked' : ''}> 完成后启动监控</label>
    <p class="muted">启动监控后，检测到有人进入会抓拍并按上面的设置通知您；也可以稍后在设置页启停监控。</p>
    ${W.error ? `<div class="wz-err">${esc(W.error)}</div>` : ''}`;
}

function wizardFootHtml(): string {
  const step = W.step;
  const busy = W.busy;
  const left: string[] = [];
  if (step > 0) {
    left.push(`<button class="btn" type="button" data-action="wizard-prev"${busy ? ' disabled' : ''}>上一步</button>`);
  }
  if (step > 0 && step < 4) {
    left.push(`<button class="btn ghost" type="button" data-action="wizard-skip-step"${busy ? ' disabled' : ''}>跳过</button>`);
  }
  const right: string[] = [];
  if (step === 0) {
    right.push('<button class="btn primary" type="button" data-action="wizard-next">开始</button>');
  } else if (step < 4) {
    right.push(`<button class="btn primary" type="button" data-action="wizard-next"${busy ? ' disabled' : ''}>下一步</button>`);
  } else {
    right.push(
      `<button class="btn primary" type="button" data-action="wizard-finish"${W.finishBusy ? ' disabled' : ''}>${W.finishBusy ? '处理中…' : '完成'}</button>`,
    );
  }
  return `<div class="wz-foot-left">${left.join('')}</div><div class="wz-foot-right">${right.join('')}</div>`;
}

function renderWizard(): void {
  if (!W.open) return;
  const step = WIZARD_STEPS[W.step] || WIZARD_STEPS[0];
  $('wizard-steps').innerHTML = wizardStepsHtml();
  let body = '';
  if (W.step === 0) body = wizardWelcomeBody();
  else if (W.step === 1) body = wizardCameraBody();
  else if (W.step === 2) body = wizardNotifyBody();
  else if (W.step === 3) body = wizardOwnerBody();
  else body = wizardFinishBody();
  $('wizard-body').innerHTML = `<div class="wz-title"><h2 id="wizard-title">${esc(step.title)}</h2><p class="wz-sub">${esc(step.sub)}</p></div>${body}`;
  $('wizard-foot').innerHTML = wizardFootHtml();
  hookImgFallbacks($('wizard-body'));
}

function syncWizardInput(t: HTMLInputElement | HTMLSelectElement): void {
  const key = t.dataset.wkey;
  if (!key || !W.open) return;
  if (key === 'cameraIndex') {
    const n = Number(t.value);
    W.cameraIndex = Number.isFinite(n) ? n : 0;
    W.probePath = '';
    W.probeMsg = '';
    W.probeErr = '';
    W.ownerPath = '';
  } else if (key === 'rtsp') {
    W.rtspTouched = true;
    W.cameraSource = t.value;
  } else if (key === 'webhook') {
    W.webhook = t.value;
  } else if (key === 'ownerName') {
    W.ownerName = t.value;
  } else if (key === 'ownerImgInput') {
    W.ownerImgInput = t.value;
  } else if (key === 'startAfter' && t instanceof HTMLInputElement && t.type === 'checkbox') {
    W.startAfter = t.checked;
  }
}

async function loadWizardCameras(): Promise<void> {
  W.camsLoading = true;
  W.camsErr = '';
  renderWizard();
  try {
    const res = await invoke<CameraListResult>('list_cameras');
    if (res.ok) {
      W.cams = res.videos || [];
      if (W.cameraIndex >= W.cams.length || W.cameraIndex < 0) W.cameraIndex = 0;
    } else {
      W.cams = [];
      W.camsErr = res.error || '设备枚举失败';
    }
  } catch (e) {
    W.cams = [];
    W.camsErr = String(e);
  } finally {
    W.camsLoaded = true;
    W.camsLoading = false;
    renderWizard();
  }
}

async function wizardProbe(): Promise<void> {
  if (W.probeBusy) return;
  W.probeBusy = true;
  W.probePath = '';
  W.probeMsg = '';
  W.probeErr = '';
  W.error = '';
  renderWizard();
  try {
    const res = await invoke<ProbeCameraResult>('probe_camera', { device: W.cameraIndex });
    if (res.ok && res.image_path) {
      W.probePath = res.image_path;
      W.probeMsg = res.message || '画面正常';
    } else {
      W.probeErr = res.error || res.message || '未知错误';
    }
  } catch (e) {
    W.probeErr = String(e);
  } finally {
    W.probeBusy = false;
    renderWizard();
  }
}

async function wizardCameraNext(): Promise<void> {
  if (W.busy) return;
  W.busy = true;
  W.error = '';
  renderWizard();
  try {
    const req: Record<string, unknown> = { camera_index: W.cameraIndex };
    if (W.rtspTouched && W.cameraSource.trim() !== '') req.camera_source = W.cameraSource.trim();
    const updated = await invoke<SettingsData>('save_settings', { req });
    S.settings = updated;
    W.changed = true;
    W.step = 2;
  } catch (e) {
    W.error = `保存摄像头设置失败：${String(e)}`;
  } finally {
    W.busy = false;
    renderWizard();
  }
}

async function wizardSaveWebhook(): Promise<boolean> {
  const v = W.webhook.trim();
  if (!v) return true;
  if (v.includes('***')) {
    W.webhook = '';
    return true;
  }
  try {
    const updated = await invoke<SettingsData>('save_settings', {
      req: { notify_wecom_webhook: v },
    });
    S.settings = updated;
    W.changed = true;
    W.webhook = '';
    return true;
  } catch (e) {
    W.error = `保存企业微信 Webhook 失败：${String(e)}`;
    return false;
  }
}

async function wizardNotifyTest(): Promise<void> {
  if (W.notifyBusy) return;
  W.notifyBusy = true;
  W.notifyMsg = '';
  W.notifyErr = '';
  W.error = '';
  renderWizard();
  try {
    if (!(await wizardSaveWebhook())) {
      W.notifyErr = W.error || '保存 Webhook 失败';
      W.error = '';
      return;
    }
    const res = await invoke<NotifyTestResult>('test_notify', { channel: 'wecom_bot', send: false });
    W.notifyPreview = res;
    if (!res.ok) W.notifyErr = `预览失败：${res.error || '未知错误'}`;
    else W.notifyMsg = '预览已生成，确认无误后点击「确认发送到企业微信群」。';
  } catch (e) {
    W.notifyErr = `测试发送失败：${String(e)}`;
  } finally {
    W.notifyBusy = false;
    renderWizard();
  }
}

async function wizardNotifySend(): Promise<void> {
  if (W.notifyBusy) return;
  const ok = await askConfirm('发送测试通知', '确认发送到企业微信群？', '确认发送');
  if (!ok) return;
  W.notifyBusy = true;
  W.notifyMsg = '';
  W.notifyErr = '';
  W.error = '';
  renderWizard();
  try {
    const res = await invoke<NotifyTestResult>('test_notify', { channel: 'wecom_bot', send: true });
    W.notifyPreview = res;
    if (res.ok) W.notifyMsg = '已发送测试消息，请在企业微信群查看。';
    else W.notifyErr = `发送失败：${res.error || '未知错误'}`;
  } catch (e) {
    W.notifyErr = `发送失败：${String(e)}`;
  } finally {
    W.notifyBusy = false;
    renderWizard();
  }
}

async function wizardNotifyNext(): Promise<void> {
  if (W.busy) return;
  W.busy = true;
  W.error = '';
  renderWizard();
  try {
    if (!(await wizardSaveWebhook())) return;
    W.notifyBusy = false;
    W.notifyPreview = null;
    W.notifyMsg = '';
    W.notifyErr = '';
    W.step = 3;
  } finally {
    W.busy = false;
    renderWizard();
  }
}

async function wizardOwnerShot(): Promise<void> {
  if (W.ownerBusy) return;
  W.ownerBusy = true;
  W.ownerMsg = '';
  W.ownerErr = '';
  W.error = '';
  renderWizard();
  try {
    const res = await invoke<ProbeCameraResult>('probe_camera', { device: W.cameraIndex });
    if (res.ok && res.image_path) {
      W.ownerPath = res.image_path;
      W.ownerMsg = '已抓拍，请点击「用这张照片注册」。';
    } else {
      W.ownerErr = `抓拍失败：${res.error || res.message || '未知错误'}`;
    }
  } catch (e) {
    W.ownerErr = `抓拍失败：${String(e)}`;
  } finally {
    W.ownerBusy = false;
    renderWizard();
  }
}

async function wizardOwnerEnroll(fromShot: boolean): Promise<void> {
  if (W.ownerBusy) return;
  const name = W.ownerName.trim();
  if (!name) {
    W.ownerErr = '请填写称呼';
    renderWizard();
    return;
  }
  if ([...name].length > 32) {
    W.ownerErr = '称呼不能超过 32 个字符';
    renderWizard();
    return;
  }
  if (/[\u0000-\u001f\u007f]/.test(name)) {
    W.ownerErr = '称呼不能包含控制字符';
    renderWizard();
    return;
  }
  const imgPath = fromShot ? W.ownerPath : W.ownerImgInput.trim();
  if (!imgPath) {
    W.ownerErr = fromShot ? '请先用摄像头拍一张照片' : '请先填写图片文件路径';
    renderWizard();
    return;
  }
  W.ownerBusy = true;
  W.ownerMsg = '';
  W.ownerErr = '';
  W.error = '';
  renderWizard();
  try {
    const res = await invoke<EnrollOwnerResult>('enroll_owner', {
      name,
      image_path: imgPath,
      use_camera: false,
      device: W.cameraIndex,
    });
    if (res.ok) {
      W.ownerRegistered = true;
      W.ownerTemplates = res.templates_added;
      W.ownerMsg = res.message || `已注册（模板数 ${res.templates_added}）`;
    } else {
      W.ownerErr = res.error || res.message || '注册失败';
    }
  } catch (e) {
    W.ownerErr = `注册失败：${String(e)}`;
  } finally {
    W.ownerBusy = false;
    renderWizard();
  }
}

function wizardNext(): void {
  if (W.busy) return;
  if (W.step === 0) {
    W.step = 1;
    W.error = '';
    renderWizard();
    if (!W.camsLoaded && !W.camsLoading) void loadWizardCameras();
  } else if (W.step === 1) {
    void wizardCameraNext();
  } else if (W.step === 2) {
    void wizardNotifyNext();
  } else if (W.step === 3) {
    W.step = 4;
    W.error = '';
    renderWizard();
  }
}

function wizardPrev(): void {
  if (W.busy || W.step <= 0) return;
  W.error = '';
  W.step -= 1;
  renderWizard();
  if (W.step === 1 && !W.camsLoaded && !W.camsLoading) void loadWizardCameras();
}

function wizardSkipStep(): void {
  if (W.busy || W.step <= 0 || W.step >= 4) return;
  W.error = '';
  W.probeErr = '';
  W.notifyErr = '';
  W.ownerErr = '';
  W.step += 1;
  renderWizard();
  if (W.step === 1 && !W.camsLoaded && !W.camsLoading) void loadWizardCameras();
}

async function afterWizardClose(): Promise<void> {
  const changed = W.changed;
  closeWizard();
  if (changed) renderSettings();
  await refreshData();
  if (S.view === 'settings') renderSettings();
}

async function wizardSkipAll(): Promise<void> {
  if (W.busy) return;
  if (!W.editMode) {
    W.busy = true;
    W.error = '';
    renderWizard();
    try {
      const updated = await invoke<SettingsData>('save_settings', { req: { ui_onboarded: true } });
      S.settings = updated;
      W.changed = true;
    } catch (e) {
      W.error = `保存引导状态失败：${String(e)}`;
      W.busy = false;
      renderWizard();
      return;
    }
    W.busy = false;
  }
  await afterWizardClose();
  toast('已跳过引导，可在设置中重新打开使用指导');
}

async function wizardFinish(): Promise<void> {
  if (W.finishBusy) return;
  W.finishBusy = true;
  W.error = '';
  renderWizard();
  if (!W.editMode) {
    try {
      const updated = await invoke<SettingsData>('save_settings', { req: { ui_onboarded: true } });
      S.settings = updated;
      W.changed = true;
    } catch (e) {
      W.error = `保存引导状态失败：${String(e)}`;
      W.finishBusy = false;
      renderWizard();
      return;
    }
  }
  let startFail = '';
  let startMsg = '';
  if (W.startAfter) {
    try {
      const res = await invoke<ControlResult>('start_monitor');
      if (!res.ok) startFail = res.error || res.message || '未知错误';
      else startMsg = res.message || '';
    } catch (e) {
      startFail = String(e);
    }
  }
  const shouldStart = W.startAfter;
  W.finishBusy = false;
  await afterWizardClose();
  if (startFail) toast(`监控未启动：${startFail}`);
  else if (shouldStart) toast(startMsg || '已完成设置，监控已启动');
  else toast('设置已完成');
}

// ---------------------------------------------------------------- confirm dialog

let confirmResolve: ((v: boolean) => void) | null = null;

function askConfirm(title: string, text: string, okLabel = '确认'): Promise<boolean> {
  $('confirm-title').textContent = title;
  $('confirm-sub').textContent = '';
  $('confirm-text').textContent = text;
  $('confirm-ok').textContent = okLabel;
  $('confirm-modal').hidden = false;
  return new Promise((resolve) => {
    confirmResolve = resolve;
  });
}

function settleConfirm(v: boolean): void {
  $('confirm-modal').hidden = true;
  const r = confirmResolve;
  confirmResolve = null;
  if (r) r(v);
}

// ---------------------------------------------------------------- image fallback & modal

function hookImgFallbacks(root: ParentNode): void {
  root.querySelectorAll<HTMLImageElement>('img[data-fallback]').forEach((img) => {
    if (img.dataset.hooked === '1') return;
    img.dataset.hooked = '1';
    img.addEventListener('error', () => {
      img.style.display = 'none';
    });
  });
}

let toastTimer: number | undefined;
function toast(msg: string): void {
  const t = $('toast');
  t.textContent = msg;
  t.classList.add('show');
  if (toastTimer) window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => t.classList.remove('show'), 2200);
}

function fallbackDiv(text: string): HTMLDivElement {
  const d = document.createElement('div');
  d.className = 'media-fallback';
  d.textContent = text;
  return d;
}

function openMedia(o: { jpg: string; mp4: string; title: string; sub: string }): void {
  const modal = $('modal');
  const body = $('modal-body');
  const foot = $('modal-foot');
  $('modal-title').textContent = o.title || '抓拍详情';
  $('modal-sub').textContent = o.sub || '';

  let html = '';
  if (o.jpg) {
    html += `<img class="media-img" src="${esc(src(o.jpg))}" alt="${esc(o.title || '抓拍')}">`;
  }
  if (o.mp4) {
    html += `<video controls preload="metadata" playsinline src="${esc(src(o.mp4))}"></video>`;
  }
  if (!html) {
    html = '<div class="error-block"><b>无媒体</b>该事件没有可查看的抓拍图片或录像。</div>';
  }
  body.innerHTML = html;

  const img = body.querySelector<HTMLImageElement>('img.media-img');
  if (img) {
    img.addEventListener('error', () => {
      img.replaceWith(fallbackDiv('图片无法加载，可能文件已被清理或不在允许的目录中。'));
    });
  }
  const video = body.querySelector<HTMLVideoElement>('video');
  if (video) {
    video.addEventListener('error', () => {
      if (!body.querySelector('.media-fallback')) {
        body.appendChild(fallbackDiv('内置播放器无法播放该录像，可用系统播放器打开。'));
      }
    });
  }

  foot.innerHTML = `${
    o.mp4
      ? `<button class="btn" type="button" data-action="open-system" data-path="${esc(o.mp4)}">用系统播放器打开</button>`
      : ''
  }<button class="btn primary" type="button" data-action="close-modal">关闭</button>`;
  modal.hidden = false;
}

function closeModal(): void {
  const modal = $('modal');
  modal.hidden = true;
  $('modal-body').innerHTML = '';
}

// ---------------------------------------------------------------- views & rendering

function renderAll(): void {
  updateStatusUI();
  renderOverview();
  renderEvents();
  renderAlbum();
  renderPeople();
  renderSettings();
}

function switchView(view: ViewName): void {
  S.view = view;
  document.querySelectorAll<HTMLElement>('.view').forEach((v) => {
    v.classList.toggle('active', v.id === `view-${view}`);
  });
  document.querySelectorAll<HTMLElement>('.nav-item').forEach((b) => {
    b.classList.toggle('active', b.dataset.view === view);
  });
  const [title, sub] = TITLES[view];
  $('page-title').textContent = title;
  const winTitle = document.getElementById('win-title');
  if (winTitle) winTitle.textContent = title;
  $('page-sub').textContent = sub;
  $('main-scroll').scrollTop = 0;
  if (view === 'settings' && S.updateDot) {
    S.updateDot = false;
    syncNavDot();
  }
}

// ---------------------------------------------------------------- data loading

async function refreshEventsList(): Promise<void> {
  if (S.eventsLoading) return;
  S.eventsLoading = true;
  renderEvents();
  try {
    const rows = await invoke<EventRow[]>('list_events', { limit: PAGE, offset: 0 });
    S.events = rows;
    S.eventsDone = rows.length < PAGE;
    S.eventsErr = '';
  } catch (e) {
    S.eventsErr = String(e);
  } finally {
    S.eventsLoading = false;
    renderEvents();
    renderOverview();
    hookImgFallbacks($('view-overview'));
  }
}

async function loadMoreEvents(): Promise<void> {
  if (S.eventsLoading || S.eventsDone) return;
  S.eventsLoading = true;
  renderEvents();
  try {
    const rows = await invoke<EventRow[]>('list_events', { limit: PAGE, offset: S.events.length });
    S.events = S.events.concat(rows);
    S.eventsDone = rows.length < PAGE;
    S.eventsErr = '';
  } catch (e) {
    S.eventsErr = String(e);
  } finally {
    S.eventsLoading = false;
    renderEvents();
  }
}

async function refreshData(): Promise<void> {
  const evLimit = Math.max(PAGE, S.events.length);
  const [stR, evR, capR, visR, pplR] = await Promise.allSettled([
    invoke<StatusPayload>('get_status'),
    invoke<EventRow[]>('list_events', { limit: evLimit, offset: 0 }),
    invoke<CaptureDay[]>('list_captures', { limit: CAPTURE_LIMIT }),
    invoke<VisionSummary>('get_vision_summary'),
    invoke<PeoplePayload>('list_people'),
  ]);
  if (stR.status === 'fulfilled') {
    S.status = stR.value;
    S.statusErr = stR.value.error || '';
  } else {
    S.statusErr = String(stR.reason);
  }
  if (evR.status === 'fulfilled') {
    S.events = evR.value;
    S.eventsDone = evR.value.length < evLimit;
    S.eventsErr = '';
  } else {
    S.eventsErr = String(evR.reason);
  }
  if (capR.status === 'fulfilled') {
    S.captures = capR.value;
    S.capturesErr = '';
  } else {
    S.capturesErr = String(capR.reason);
  }
  if (visR.status === 'fulfilled') {
    S.vision = visR.value;
  } else {
    S.vision = { available: false, stranger_pending: 0, strangers: [], error: String(visR.reason) };
  }
  if (pplR.status === 'fulfilled') {
    S.people = pplR.value;
    S.peopleErr = pplR.value.error || '';
  } else {
    S.peopleErr = String(pplR.reason);
  }
  // 不重绘设置页：避免轮询覆盖用户正在编辑但未保存的输入
  updateStatusUI();
  renderOverview();
  renderEvents();
  renderAlbum();
  renderPeople();
}

async function pollStatus(): Promise<void> {
  if (document.hidden) return;
  try {
    const st = await invoke<StatusPayload>('get_status');
    const prev = S.status;
    S.status = st;
    S.statusErr = st.error || '';
    updateStatusUI();
    const keyOf = (s: StatusPayload | null): string =>
      s ? `${s.online}|${s.paused}|${s.events_today ?? ''}|${s.last_event_at ?? ''}|${s.recording ?? ''}` : '';
    if (keyOf(prev) !== keyOf(st)) {
      await refreshData();
    }
  } catch (e) {
    S.statusErr = String(e);
    updateStatusUI();
  }
}

function startPolling(): void {
  stopPolling();
  pollTimer = window.setInterval(() => {
    void pollStatus();
  }, POLL_MS);
}

function stopPolling(): void {
  if (pollTimer !== undefined) {
    window.clearInterval(pollTimer);
    pollTimer = undefined;
  }
}

function nextFrame(): Promise<void> {
  return new Promise((resolve) => {
    requestAnimationFrame(() => window.setTimeout(resolve, 0));
  });
}

async function sendReady(ok: boolean): Promise<void> {
  const payload = {
    ok,
    title: document.title,
    page: S.view,
    data: {
      status_online: !!(S.status && S.status.online),
      events_count: S.events.length,
      captures_count: S.captures.reduce((n, d) => n + d.items.length, 0),
      stranger_pending: S.vision?.stranger_pending ?? 0,
      people_count: S.people?.people.length ?? 0,
      pending_count: S.vision?.stranger_pending ?? 0,
      settings_loaded: !!S.settings,
      owner_registered: !!(S.people?.owner.registered),
      onboarded: !!(S.settings && S.settings.ui && S.settings.ui.onboarded),
    },
    errors: S.initErrors,
    ua: navigator.userAgent,
    href: location.href,
    ts: new Date().toISOString(),
  };
  try {
    await invoke('ui_ready', { payload });
  } catch (e) {
    // Backend not reachable (e.g. plain browser preview) — surface readably.
    toast(`界面自检回执失败：${String(e)}`);
  }
}

async function initialLoad(): Promise<void> {
  stopPolling();
  S.loaded = false;
  renderAll();
  const [stR, evR, capR, visR, infoR, pplR, setR, autoR] = await Promise.allSettled([
    invoke<StatusPayload>('get_status'),
    invoke<EventRow[]>('list_events', { limit: PAGE, offset: 0 }),
    invoke<CaptureDay[]>('list_captures', { limit: CAPTURE_LIMIT }),
    invoke<VisionSummary>('get_vision_summary'),
    invoke<AppInfo>('app_info'),
    invoke<PeoplePayload>('list_people'),
    invoke<SettingsData>('get_settings'),
    invoke<AutostartResult>('autostart_status'),
  ]);
  const errors: string[] = [];
  if (stR.status === 'fulfilled') {
    S.status = stR.value;
    S.statusErr = stR.value.error || '';
    if (S.statusErr) errors.push(`状态：${S.statusErr}`);
  } else {
    S.statusErr = String(stR.reason);
    errors.push(`状态：${S.statusErr}`);
  }
  if (evR.status === 'fulfilled') {
    S.events = evR.value;
    S.eventsDone = evR.value.length < PAGE;
    S.eventsErr = '';
  } else {
    S.events = [];
    S.eventsErr = String(evR.reason);
    errors.push(`事件：${S.eventsErr}`);
  }
  if (capR.status === 'fulfilled') {
    S.captures = capR.value;
    S.capturesErr = '';
  } else {
    S.captures = [];
    S.capturesErr = String(capR.reason);
    errors.push(`相册：${S.capturesErr}`);
  }
  if (visR.status === 'fulfilled') {
    S.vision = visR.value;
    if (visR.value.error) errors.push(`识别：${visR.value.error}`);
  } else {
    S.vision = { available: false, stranger_pending: 0, strangers: [], error: String(visR.reason) };
    errors.push(`识别：${String(visR.reason)}`);
  }
  if (infoR.status === 'fulfilled') {
    S.appInfo = infoR.value;
    S.selftestPage = infoR.value.selftest_page || null;
    S.selftest = !!infoR.value.selftest;
  } else {
    S.selftest = false;
    errors.push(`信息：${String(infoR.reason)}`);
  }
  if (pplR.status === 'fulfilled') {
    S.people = pplR.value;
    S.peopleErr = pplR.value.error || '';
    if (S.peopleErr) errors.push(`人物：${S.peopleErr}`);
  } else {
    S.people = null;
    S.peopleErr = String(pplR.reason);
    errors.push(`人物：${S.peopleErr}`);
  }
  if (setR.status === 'fulfilled') {
    S.settings = setR.value;
    S.settingsErr = '';
  } else {
    S.settings = null;
    S.settingsErr = String(setR.reason);
    errors.push(`设置：${S.settingsErr}`);
  }
  if (autoR.status === 'fulfilled') {
    S.autostart = autoR.value;
  } else {
    S.autostart = { ok: false, enabled: false, message: '读取开机自启失败', error: String(autoR.reason) };
  }
  S.initErrors = errors;
  S.loaded = true;
  if (S.selftestPage && ['overview', 'people', 'album', 'events', 'settings'].includes(S.selftestPage)) {
    switchView(S.selftestPage as ViewName);
  }
  renderAll();
  await nextFrame();
  await sendReady(errors.length === 0);
  startPolling();
  // F7-B3：非自检模式下尝试自动恢复期望运行的监控，并静默检查更新
  if (!S.selftest) {
    void maybeAutoResumeMonitor();
    void doCheckUpdate(false);
  }
  // 首次使用指导：非自检模式且尚未完成引导时自动打开（不阻塞 ui_ready）
  if (!S.selftest && S.settings && S.settings.ui && !S.settings.ui.onboarded && !W.open) {
    openWizard(false);
  }
}

// ---------------------------------------------------------------- theme & events

type ThemeMode = 'auto' | 'light' | 'dark';
const THEME_MODES: ThemeMode[] = ['auto', 'light', 'dark'];

function readThemeMode(): ThemeMode {
  try {
    const v = localStorage.getItem('rw-theme');
    if (v === 'auto' || v === 'light' || v === 'dark') return v;
  } catch {
    /* storage unavailable: default auto */
  }
  return 'auto';
}

function initTheme(): void {
  const root = document.documentElement;
  const label = $('theme-label');
  const btn = $('theme-btn');
  const mq: MediaQueryList | null =
    typeof window.matchMedia === 'function' ? window.matchMedia('(prefers-color-scheme: dark)') : null;
  let mode: ThemeMode = readThemeMode();
  const apply = (): void => {
    const effective: 'light' | 'dark' = mode === 'auto' ? (mq && mq.matches ? 'dark' : 'light') : mode;
    root.dataset.theme = effective;
    if (label) label.textContent = mode === 'auto' ? '自动' : mode === 'light' ? '浅色' : '深色';
    if (btn) {
      const name = mode === 'auto' ? '自动（跟随系统）' : mode === 'light' ? '浅色' : '深色';
      btn.title = `主题：${name}，点击切换（自动 → 浅色 → 深色）`;
    }
  };
  apply();
  btn?.addEventListener('click', () => {
    const i = THEME_MODES.indexOf(mode);
    mode = THEME_MODES[(i + 1) % THEME_MODES.length];
    try {
      localStorage.setItem('rw-theme', mode);
    } catch {
      /* storage unavailable: keep in-memory only */
    }
    apply();
  });
  if (mq) {
    const onChange = (): void => {
      if (mode === 'auto') apply();
    };
    if (typeof mq.addEventListener === 'function') {
      mq.addEventListener('change', onChange);
    } else {
      // 旧版 WebView 兼容
      (mq as unknown as { addListener?: (cb: () => void) => void }).addListener?.(onChange);
    }
  }
}

function initEvents(): void {
  document.addEventListener('click', (ev) => {
    const target = ev.target as HTMLElement | null;
    if (!target) return;

    if (target.id === 'modal') {
      closeModal();
      return;
    }
    if (target.id === 'mark-modal') {
      closeMarkModal();
      return;
    }
    if (target.id === 'confirm-modal') {
      settleConfirm(false);
      return;
    }
    const nav = target.closest<HTMLElement>('[data-view]');
    if (nav && nav.dataset.view) {
      switchView(nav.dataset.view as ViewName);
      return;
    }
    const actEl = target.closest<HTMLElement>('[data-action]');
    if (!actEl) return;
    const action = actEl.dataset.action || '';
    if (action === 'open-media') {
      ev.preventDefault();
      openMedia({
        jpg: actEl.dataset.jpg || '',
        mp4: actEl.dataset.mp4 || '',
        title: actEl.dataset.title || '抓拍详情',
        sub: actEl.dataset.sub || '',
      });
    } else if (action === 'close-modal') {
      closeModal();
    } else if (action === 'go-people') {
      void openPeopleForMark();
    } else if (action === 'people-filter') {
      const f = actEl.dataset.filter;
      if (f === 'all' || f === 'owner' || f === 'known' || f === 'pending') {
        S.peopleFilter = f;
        renderPeople();
      }
    } else if (action === 'refresh-people') {
      void refreshPeopleRelated();
    } else if (action === 'open-mark') {
      const p = findPerson(Number(actEl.dataset.personId || '0'));
      if (p) openMarkModal(p);
    } else if (action === 'ignore-person' || action === 'block-person') {
      const p = findPerson(Number(actEl.dataset.personId || '0'));
      if (p) void doPersonAction(p, action === 'ignore-person' ? 'ignore' : 'block');
    } else if (action === 'split-person') {
      const p = findPerson(Number(actEl.dataset.personId || '0'));
      const embId = Number(actEl.dataset.embeddingId || '0');
      if (p && embId > 0) {
        void askConfirm(
          '拆分最近一次出现',
          '将把这位人物最近一次出现拆成新的待辨认人物簇。如果这是误合并，拆分后可以单独标记或忽略新人物。',
          '确认拆分',
        ).then((ok) => {
          if (ok) void doPersonAction(p, 'split', embId);
        });
      }
    } else if (action === 'refresh-settings') {
      void loadSettings();
    } else if (action === 'save-settings') {
      void saveSettingsGroup(actEl);
    } else if (action === 'start-monitor') {
      void doMonitorControl('start_monitor');
    } else if (action === 'stop-monitor') {
      void doMonitorControl('stop_monitor');
    } else if (action === 'test-notify') {
      void doTestNotify(false);
    } else if (action === 'test-notify-channel') {
      void doTestNotify(false, actEl.dataset.channel || 'wecom_bot');
    } else if (action === 'toggle-notify-card') {
      // 渠道卡片展开/收起；点击卡片头的开关本身不触发展开
      if (target.closest('.ch-toggle')) return;
      const id = actEl.dataset.channel || '';
      const card = actEl.closest<HTMLElement>('.channel-card');
      if (!id || !card) return;
      const open = !card.classList.contains('open');
      card.classList.toggle('open', open);
      const body = card.querySelector<HTMLElement>('.channel-body');
      if (body) body.hidden = !open;
      S.notifyOpen[id] = open;
    } else if (action === 'notify-confirm-send') {
      const channel = S.notifyPreview?.channel || S.settings?.notify.channels?.[0] || S.settings?.notify.channel || 'wecom_bot';
      void askConfirm(
        '发送测试通知',
        `将真实联网向渠道「${notifyChannelName(channel)}」发送一条测试消息，可能让对方收到通知。确认继续？`,
        '确认发送',
      ).then((ok) => {
        if (ok) void doTestNotify(true, channel);
      });
    } else if (action === 'check-update') {
      void doCheckUpdate(true);
    } else if (action === 'download-update') {
      void doDownloadUpdate();
    } else if (action === 'toggle-autostart') {
      void doToggleAutostart();
    } else if (action === 'go-events') {
      ev.preventDefault();
      switchView('events');
    } else if (action === 'load-more-events') {
      void loadMoreEvents();
    } else if (action === 'refresh-events') {
      void refreshEventsList();
    } else if (action === 'refresh-all') {
      void initialLoad();
    } else if (action === 'event-detail') {
      const id = Number(actEl.dataset.id || '0');
      const row = S.events.find((e) => e.id === id);
      if (!row) return;
      if (row.snapshot_path || row.video_path) {
        openMedia({
          jpg: row.snapshot_path || '',
          mp4: row.video_path || '',
          title: eventTitle(row),
          sub: `${fmtFull(row.ts_ms)} · ${eventSub(row)}`,
        });
      } else {
        toast('该事件没有抓拍图片或录像');
      }
    } else if (action === 'open-system') {
      const p = actEl.dataset.path || '';
      if (!p) return;
      invoke<string>('open_video', { path: p })
        .then((msg) => toast(msg))
        .catch((err) => toast(`打开失败：${String(err)}`));
    } else if (action === 'open-wizard') {
      openWizard(true);
    } else if (action === 'wizard-next') {
      wizardNext();
    } else if (action === 'wizard-prev') {
      wizardPrev();
    } else if (action === 'wizard-skip-step') {
      wizardSkipStep();
    } else if (action === 'wizard-reload-cams') {
      void loadWizardCameras();
    } else if (action === 'wizard-probe') {
      void wizardProbe();
    } else if (action === 'wizard-notify-test') {
      void wizardNotifyTest();
    } else if (action === 'wizard-notify-confirm') {
      void wizardNotifySend();
    } else if (action === 'wizard-owner-shot') {
      void wizardOwnerShot();
    } else if (action === 'wizard-owner-enroll-cam') {
      void wizardOwnerEnroll(true);
    } else if (action === 'wizard-owner-enroll-file') {
      void wizardOwnerEnroll(false);
    } else if (action === 'wizard-finish') {
      void wizardFinish();
    }
  });

  document.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') {
      closeModal();
      closeMarkModal();
      settleConfirm(false);
    }
    if (ev.key === 'Enter' && S.markTarget && !$('mark-modal').hidden) {
      ev.preventDefault();
      void confirmMark();
    }
  });

  document.addEventListener('input', (ev) => {
    const t = ev.target as HTMLElement | null;
    if (t instanceof HTMLInputElement || t instanceof HTMLSelectElement) {
      liveValidateInput(t);
      syncWizardInput(t);
      updateSettingsDirty(t.closest('.set-group'));
    }
  });

  document.addEventListener('change', (ev) => {
    const t = ev.target as HTMLElement | null;
    if (t instanceof HTMLSelectElement) syncWizardInput(t);
    if (t instanceof HTMLInputElement || t instanceof HTMLSelectElement) {
      updateSettingsDirty(t.closest('.set-group'));
    }
  });

  $('wizard-skip').addEventListener('click', () => void wizardSkipAll());

  $('mark-confirm').addEventListener('click', () => void confirmMark());
  $('mark-cancel').addEventListener('click', () => closeMarkModal());
  $('mark-kind').addEventListener('change', () => syncMarkKind());
  $('mark-modal-close').addEventListener('click', () => closeMarkModal());
  $('confirm-ok').addEventListener('click', () => settleConfirm(true));
  $('confirm-cancel').addEventListener('click', () => settleConfirm(false));
  $('modal-close').addEventListener('click', () => closeModal());

  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      stopPolling();
    } else {
      void pollStatus();
      startPolling();
    }
  });
}

// ---------------------------------------------------------------- 自绘标题栏（F6-A）
// 顶栏拖拽/双击最大化由 data-tauri-drag-region 内建脚本（tauri drag.js）处理：
// 该脚本在 mousedown(detail=2) 时直接 invoke internal_toggle_maximize（core:window:default 已含），
// 这里**不再**额外绑定 dblclick，避免同一次双击被切换两次而抵消。

function initTitlebar(): void {
  let win: TauriWindow;
  try {
    win = getCurrentWindow();
  } catch {
    return; // 非 Tauri 环境（浏览器预览）：不报错、不阻断初始化
  }
  const minBtn = document.getElementById('win-min');
  const maxBtn = document.getElementById('win-max');
  const closeBtn = document.getElementById('win-close');

  const call = (fn: () => Promise<unknown>): void => {
    try {
      void fn().catch(() => {
        /* 权限缺失 / 非 Tauri 环境：静默忽略，不阻断界面 */
      });
    } catch {
      /* ignore */
    }
  };

  const syncMax = (): void => {
    if (!maxBtn) return;
    try {
      void win
        .isMaximized()
        .then((m) => {
          maxBtn.classList.toggle('is-max', !!m);
          maxBtn.title = m ? '还原' : '最大化';
          maxBtn.setAttribute('aria-label', m ? '还原窗口' : '最大化窗口');
        })
        .catch(() => {});
    } catch {
      /* ignore */
    }
  };

  minBtn?.addEventListener('click', () => call(() => win.minimize()));
  maxBtn?.addEventListener('click', () => {
    call(() => win.toggleMaximize());
    window.setTimeout(syncMax, 120);
  });
  closeBtn?.addEventListener('click', () => call(() => win.close()));

  syncMax();
  try {
    void win
      .onResized(() => syncMax())
      .then((unlisten) => {
        window.addEventListener('beforeunload', () => void unlisten());
      })
      .catch(() => {});
  } catch {
    /* ignore */
  }
}

function init(): void {
  initTheme();
  initTitlebar();
  initEvents();
  void initialLoad();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', init);
} else {
  init();
}
