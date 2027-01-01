import './style.css';
import { convertFileSrc, invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow, type Window as TauriWindow } from '@tauri-apps/api/window';
import { resolveInitialCollapsed, updateBadgeModel, shouldToastAutoUpdate } from './sidebar-state';
import { shouldOpenPersonDetail, mergeTargetOptions, renderPreviewText, personRequestKey, shouldCloseDrawerAfterAction, personDetailHasCluster, peopleSummaryText } from './person-detail-state';
import {
  buildBackendEventFilter, isDateOrderValid, pageSelectionState, toggleManyIds,
  buildDeleteConfirmText, sumDeleteSummaries,
} from './events-batch-state';
import type { UiEventFilter, DeleteSummaryPart } from './events-batch-state';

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

type DeletePreviewDto = {
  requestedEvents: number;
  foundEvents: number;
  deletableEvents: number;
  skippedInProgressEvents: number;
  photoCount: number;
  photoBytes: number;
  videoCount: number;
  videoBytes: number;
  keptReferencedPhotos: number;
};

type DeleteSummaryDto = DeleteSummaryPart;

type StorageLastCleanup = {
  lastRunMs: number;
  trigger: string;
  removedEvents: number;
  removedFiles: number;
  freedBytes: number;
  keptReferencedFiles: number;
  failedFiles: number;
};

type StorageStatsDto = {
  totalBytes: number;
  jpgBytes: number;
  mp4Bytes: number;
  jpgCount: number;
  mp4Count: number;
  orphanJpgCount: number;
  orphanJpgBytes: number;
  eventCount: number;
  maxTotalGb: number;
  keepDays: number;
  minFreeGb: number;
  autoClean: boolean;
  checkMinutes: number;
  lastCleanup: StorageLastCleanup | null;
};

type CleanupRunDto = {
  ran: boolean;
  skippedReason: string;
  removedEvents: number;
  removedFiles: number;
  freedBytes: number;
  keptReferencedFiles: number;
  failedFiles: number;
  trigger: string;
  lastRunMs: number;
};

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
  installed_layout?: boolean;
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
  storage: { max_total_gb: number; auto_clean: boolean; min_free_gb: number };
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
  update_enabled: boolean;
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
  sha256?: string | null;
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
const EVENTS_HARD_CAP = 1000;
const CAPTURE_LIMIT = 500;
const POLL_MS = 2000;
let delOptPhotos = true;
let delOptVideos = true;
let openMediaEventId: number | null = null;
let deleteConfirmBusy = false;
let storageCleanupRunBusy = false;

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
  eventsReqSeq: 0,
  recentEvents: [] as EvLike[],
  envWarnings: [] as string[],
  eventFilter: { kindCategory: 'all', fromDate: '', toDate: '', query: '' } as UiEventFilter,
  eventSelectMode: false,
  selectedEventIds: new Set<number>(),
  storageStats: null as StorageStatsDto | null,
  storageCleanupBusy: false,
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
  // 兼容新 HHMMSS_mmm_NNNN 与旧 HHMMSS：卡片只显示 HH:MM:SS，不露出带下划线的编码
  if (!/^\d{6}(?:_|$)/.test(time)) return time;
  return `${time.slice(0, 2)}:${time.slice(2, 4)}:${time.slice(4, 6)}`;
}

function fmtHmsShort(time: string): string {
  if (!/^\d{6}(?:_|$)/.test(time)) return time;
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
  if (k.includes('family') || e.label === 'family') return `${e.name || '家人'}（家人）进入房间`;
  if (k.includes('guest') || e.label === 'guest') return `${e.name || '访客'}（访客）进入房间`;
  if (k.includes('known') || e.label === 'known') return `${e.name || '熟人'}进入房间`;
  if (k.includes('stranger') || e.label === 'stranger') return '陌生人进入房间';
  if (e.label === 'blocked') return '已拉黑人员出现';
  if (e.label === 'ignored') return '已忽略人员出现';
  if (k === 'demo') return '示例事件';
  return e.name || e.kind || '事件';
}

function eventChipText(e: EvLike): string {
  if (isPromptEv(e)) return '身份标记提醒';
  if (e.label === 'owner' || e.kind.includes('owner')) return '本人';
  if (e.label === 'family' || e.kind.includes('family')) return '家人';
  if (e.label === 'guest' || e.kind.includes('guest')) return '访客';
  if (e.label === 'known' || e.kind.includes('known')) return e.name || '熟人';
  if (e.label === 'stranger' || e.kind.includes('stranger')) {
    return e.hits > 1 ? `陌生人 · 第 ${e.hits} 次` : '陌生人 · 待辨认';
  }
  if (e.label === 'blocked') return '已拉黑';
  if (e.label === 'ignored') return '已忽略';
  return e.name || e.label || '事件';
}

function eventSub(e: EvLike): string {
  if (isPromptEv(e)) return '这个陌生人已被多次拍到，等待标记身份';
  if (e.label === 'owner' || e.kind.includes('owner')) return '本人 · 照片存证与提醒';
  if (e.label === 'family' || e.kind.includes('family')) return '家人 · 本地留存不推送不录像';
  if (e.label === 'guest' || e.kind.includes('guest')) return '访客 · 录像并提醒';
  if (e.label === 'known' || e.kind.includes('known')) return '熟人 · 录像并提醒';
  if (e.label === 'stranger' || e.kind.includes('stranger')) {
    return e.hits > 1 ? `未标记 · 第 ${e.hits} 次出现` : '未标记身份';
  }
  if (e.label === 'blocked') return '黑名单人员';
  if (e.label === 'ignored') return '已忽略，不再提醒';
  return e.name || e.label || e.kind;
}

function eventResult(e: EvLike): string {
  if (isPromptEv(e)) return '等待标记身份';
  if (e.label === 'owner' || e.kind.includes('owner')) return '照片存证与提醒';
  if (e.label === 'family' || e.kind.includes('family')) return '本地留存';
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
  if (e.label === 'family' || e.kind.includes('family')) {
    return `<span class="chip blue">${esc(e.name || '家人')}</span>`;
  }
  if (e.label === 'guest' || e.kind.includes('guest')) {
    return `<span class="chip blue">${esc(e.name || '访客')}</span>`;
  }
  if (e.label === 'known' || e.kind.includes('known')) {
    return `<span class="chip blue">${esc(e.name || '熟人')}</span>`;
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

/** T9：事件加载响应竞态判定——响应携带的请求序号不是当前最新请求序号时，不得写入状态。 */
export function shouldApplyEventsResponse(seq: number, current: number): boolean {
  return seq === current;
}

/** T9：刷新替换事件列表后，已选集与新可见 id 集合求交集，批量操作只含当前可见行。 */
export function intersectSelected(
  selected: ReadonlySet<number>,
  visibleIds: readonly number[],
): Set<number> {
  const vis = new Set(visibleIds);
  const out = new Set<number>();
  for (const id of selected) {
    if (vis.has(id)) out.add(id);
  }
  return out;
}

/** T9：hero 背景/标题/chips/「查看录像」必须取同一事件对象——优先取带媒体（抓拍图或录像）的最近事件。 */
export function pickHeroEvent<T extends { snapshot_path?: string | null; video_path?: string | null }>(
  events: readonly T[],
): T | undefined {
  return events.find((e) => !!e.snapshot_path || !!e.video_path);
}

/** T9：状态行如实反映 dry_run：外部以 --dry-run 启动时不显示「受保护中」。 */
export function statusLineSuffix(
  status: { online?: boolean; paused?: boolean; dry_run?: boolean | null } | null,
): string {
  if (status && status.online) return status.dry_run ? 'dry-run 运行中（不推送）' : '受保护中';
  if (status && status.paused) return '已暂停';
  return '离线';
}

function statusInfo(): { cls: 'online' | 'paused' | 'offline'; text: string } {
  const st = S.status;
  if (st && st.online) return { cls: 'online', text: statusLineSuffix(st) };
  if (st && st.paused) return { cls: 'paused', text: statusLineSuffix(st) };
  return { cls: 'offline', text: statusLineSuffix(st) };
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
  const statusChip = document.getElementById('sidebar-status');
  if (statusChip) statusChip.title = `${info.text}${age}`;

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
  syncUpdateBadge();
}

// ---------------------------------------------------------------- B1：侧栏手动折叠

const SIDEBAR_COLLAPSED_KEY = 'rw-sidebar-collapsed';
let sidebarCollapsed = false;

function applySidebarCollapsed(collapsed: boolean, persist: boolean): void {
  sidebarCollapsed = collapsed;
  const aside = document.querySelector<HTMLElement>('.sidebar');
  if (aside) aside.classList.toggle('sidebar-collapsed', collapsed);
  const btn = document.getElementById('sidebar-toggle');
  if (btn) {
    btn.setAttribute('aria-expanded', collapsed ? 'false' : 'true');
    btn.title = collapsed ? '展开侧边栏' : '收起侧边栏';
    btn.setAttribute('aria-label', btn.title);
  }
  if (persist) {
    try {
      localStorage.setItem(SIDEBAR_COLLAPSED_KEY, collapsed ? '1' : '0');
    } catch {
      /* storage unavailable: keep in-memory only */
    }
  }
  syncUpdateBadge();
}

function toggleSidebar(): void {
  applySidebarCollapsed(!sidebarCollapsed, true);
}

function initSidebar(): void {
  let stored: string | null = null;
  try {
    stored = localStorage.getItem(SIDEBAR_COLLAPSED_KEY);
  } catch {
    stored = null;
  }
  applySidebarCollapsed(resolveInitialCollapsed(stored, window.innerWidth), false);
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
  const fallbackCap: CaptureItem | undefined = latestDay?.items[0];
  // 概览「最近事件」与 hero 一律读无条件最近事件查询，不读带筛选残留的 S.events（T9）
  const recentPool: EvLike[] = S.recentEvents.length > 0
    ? S.recentEvents.slice(0, 20)
    : (st?.recent_events ?? []).slice(0, 20);
  const heroEv: EvLike | undefined = pickHeroEvent(recentPool);
  const pending = S.vision?.stranger_pending ?? 0;

  // --- hero（背景/标题/chips/「查看录像」取同一事件对象；无带媒体事件时退回纯抓拍展示，不跨对象拼接）
  const stamp = heroEv
    ? fmtFull(heroEv.ts_ms)
    : fallbackCap && latestDay
      ? `${latestDay.date} ${fmtHms(fallbackCap.time)}`
      : '暂无抓拍';
  const heroVisual = heroEv?.snapshot_path
    ? `<img class="hero-img" src="${esc(src(heroEv.snapshot_path))}" alt="最近一次抓拍" data-fallback>`
    : !heroEv && fallbackCap
      ? `<img class="hero-img" src="${esc(src(fallbackCap.jpg))}" alt="最近一次抓拍" data-fallback>`
      : FIGURE_SVG;
  const tags: string[] = [];
  if (heroEv) tags.push(`<span class="chip glass">${esc(eventChipText(heroEv))}</span>`);
  if (heroEv?.video_path) tags.push('<span class="chip glass">含录像</span>');
  else if (heroEv?.video_pending) tags.push('<span class="chip glass">录像生成中</span>');
  else if (!heroEv && fallbackCap?.mp4) tags.push('<span class="chip glass">含录像</span>');
  else if (!heroEv && fallbackCap?.mp4_pending) tags.push('<span class="chip glass">录像生成中</span>');

  const meta = heroEv
    ? `${fmtFull(heroEv.ts_ms)} · ${heroEv.snapshot_path ? '含抓拍照片' : '暂无抓拍照片'}${heroEv.video_path ? ' + 录像' : ''}`
    : fallbackCap && latestDay
      ? `${latestDay.date} ${fmtHms(fallbackCap.time)} · 已留存 1 张照片${fallbackCap.mp4 ? ' + 录像' : fallbackCap.mp4_pending ? ' · 录像生成中' : ''}`
      : '还没有抓拍记录';

  const heroChips: string[] = [];
  if (heroEv) {
    if (isPromptEv(heroEv)) {
      heroChips.push('<span class="chip amber">身份标记提醒</span>');
    } else if (heroEv.label === 'owner') {
      heroChips.push('<span class="chip green">本人</span>');
    } else if (heroEv.label === 'family' || heroEv.kind.includes('family')) {
      heroChips.push('<span class="chip blue">家人</span>');
    } else if (heroEv.label === 'guest' || heroEv.kind.includes('guest')) {
      heroChips.push(`<span class="chip blue">${esc(heroEv.name || '访客')}</span>`);
    } else if (heroEv.label === 'known') {
      heroChips.push(`<span class="chip blue">${esc(heroEv.name || '熟人')}</span>`);
    } else if (heroEv.label === 'stranger') {
      if (heroEv.hits > 1) heroChips.push(`<span class="chip amber">第 ${heroEv.hits} 次出现</span>`);
      heroChips.push('<span class="chip gray">未标记身份</span>');
    }
    heroChips.push(`<span class="chip gray">${esc(fmtDateTime(heroEv.ts_ms))}</span>`);
  }

  const heroButtons: string[] = [];
  if (heroEv?.snapshot_path || heroEv?.video_path) {
    const title = eventTitle(heroEv);
    const sub = `${fmtFull(heroEv.ts_ms)} · ${eventSub(heroEv)}`;
    if (heroEv.video_path) {
      heroButtons.push(
        `<button class="btn primary" type="button" data-action="open-media" data-jpg="${esc(heroEv.snapshot_path ?? '')}" data-mp4="${esc(heroEv.video_path)}" data-title="${esc(title)}" data-sub="${esc(sub)}">查看录像</button>`,
      );
      heroButtons.push(
        `<button class="btn" type="button" data-action="open-media" data-jpg="${esc(heroEv.snapshot_path ?? '')}" data-mp4="" data-title="${esc(title)}" data-sub="${esc(sub)}">查看照片</button>`,
      );
    } else {
      heroButtons.push(
        `<button class="btn primary" type="button" data-action="open-media" data-jpg="${esc(heroEv.snapshot_path ?? '')}" data-mp4="" data-title="${esc(title)}" data-sub="${esc(sub)}">查看照片</button>`,
      );
    }
  } else if (fallbackCap) {
    if (fallbackCap.mp4) {
      heroButtons.push(
        `<button class="btn primary" type="button" data-action="open-media" data-jpg="${esc(fallbackCap.jpg)}" data-mp4="${esc(fallbackCap.mp4)}" data-title="${esc(stamp)}" data-sub="">查看录像</button>`,
      );
      heroButtons.push(
        `<button class="btn" type="button" data-action="open-media" data-jpg="${esc(fallbackCap.jpg)}" data-mp4="" data-title="${esc(stamp)}" data-sub="">查看照片</button>`,
      );
    } else {
      heroButtons.push(
        `<button class="btn primary" type="button" data-action="open-media" data-jpg="${esc(fallbackCap.jpg)}" data-mp4="" data-title="${esc(stamp)}" data-sub="">查看照片</button>`,
      );
      if (fallbackCap.mp4_pending) {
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
      <h2>${esc(heroEv ? eventTitle(heroEv) : '暂无抓拍记录')}</h2>
      <p class="meta">${esc(meta)}</p>
      <div class="chips">${heroChips.join('')}</div>
      <div class="btn-row">${heroButtons.join('')}</div>
    </div>
  </div>`;

  // --- stats
  const totalShots = S.captures.reduce((n, d) => n + d.items.length, 0);
  const captureBytes = S.captures.reduce((n, d) => n + d.items.reduce((m, i) => m + i.bytes, 0), 0);
  const ss = S.storageStats;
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
    <div class="card stat" id="overview-storage-card"><div class="k">抓拍留存</div><div class="v">${ss ? esc(fmtBytes(ss.totalBytes)) : `${totalShots}<small>张</small>`}</div><div class="s">${ss ? `照片 ${esc(fmtBytes(ss.jpgBytes))} · 录像 ${esc(fmtBytes(ss.mp4Bytes))}` : `${S.captures.length} 天 · ${esc(fmtBytes(captureBytes))}`}</div></div>
  </div>`;

  // --- callout (stranger prompt)
  const promptEv = S.recentEvents.find((e) => isPromptEv(e));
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
  const recent: EvLike[] = recentPool.slice(0, 5);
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
    !heroEv && !fallbackCap && totalShots === 0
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
  const f = S.eventFilter;
  const draftIds = ['event-filter-kind', 'event-filter-from', 'event-filter-to', 'event-filter-q'] as const;
  const filterDrafts: Array<[string, string]> = [];
  for (const id of draftIds) {
    const cur = document.getElementById(id) as HTMLInputElement | HTMLSelectElement | null;
    if (cur) filterDrafts.push([id, cur.value]);
  }
  const kindOpts: Array<[UiEventFilter['kindCategory'], string]> = [
    ['all', '全部'],
    ['owner', '本人'],
    ['family', '家人'],
    ['guest', '访客'],
    ['known', '熟人'],
    ['stranger', '陌生人'],
    ['blocked', '已拉黑'],
    ['ignored', '已忽略'],
  ];
  const filterBar = `<div class="toolbar event-filter-bar">
    <select id="event-filter-kind" aria-label="事件类别">${kindOpts.map(([v, t]) => `<option value="${v}"${f.kindCategory === v ? ' selected' : ''}>${t}</option>`).join('')}</select>
    <input type="date" id="event-filter-from" value="${esc(f.fromDate)}" aria-label="开始日期" title="开始日期">
    <input type="date" id="event-filter-to" value="${esc(f.toDate)}" aria-label="结束日期" title="结束日期">
    <input type="text" id="event-filter-q" class="event-q" placeholder="名字/说明" value="${esc(f.query)}">
    <button class="btn small primary" type="button" data-action="events-apply-filter">筛选</button>
    <button class="btn small" type="button" data-action="events-reset-filter">重置</button>
    <span class="spacer"></span>
    <span class="muted">${S.eventsDone ? `共 ${S.events.length} 条` : `已加载 ${S.events.length} 条`}${S.events.length >= EVENTS_HARD_CAP ? '（已达单次加载上限 1000）' : ''}</span>
    <button class="btn small" type="button" data-action="refresh-events">刷新</button>
  </div>`;

  let batchBar = '';
  if (S.eventSelectMode) {
    const n = S.selectedEventIds.size;
    batchBar = `<div class="card batch-bar">
      <b id="event-selected-count">已选 ${n} 条</b>
      <label class="batch-chk"><input type="checkbox" id="del-opt-photos"${delOptPhotos ? ' checked' : ''}> 同时删除照片</label>
      <label class="batch-chk"><input type="checkbox" id="del-opt-videos"${delOptVideos ? ' checked' : ''}> 同时删除录像</label>
      <button class="btn small" type="button" data-action="events-select-filtered">选择全部筛选结果</button>
      <button class="btn small" type="button" data-action="events-select-none">全不选</button>
      <button class="btn small danger" type="button" data-action="events-delete-selected"${n === 0 ? ' disabled' : ''}>删除所选</button>
      <span class="spacer"></span>
      <button class="btn small" type="button" data-action="events-toggle-select">完成</button>
    </div>`;
  } else {
    batchBar = `<div class="toolbar event-batch-entry">
      <button class="btn small" type="button" data-action="events-toggle-select">批量管理</button>
      <span class="clean-older"><select id="event-clean-days" aria-label="清理天数"><option value="7">7 天</option><option value="30" selected>30 天</option><option value="90">90 天</option></select><button class="btn small" type="button" id="event-clean-older-btn" data-action="events-clean-older">清理 30 天前</button></span>
    </div>`;
  }

  const errHtml = S.eventsErr
    ? `<div class="error-block"><b>事件读取失败</b>${esc(S.eventsErr)}<button class="btn small" type="button" data-action="refresh-events">重试</button></div>`
    : '';
  const colCount = S.eventSelectMode ? 5 : 4;

  let tableHtml = '';
  if (!S.eventsErr && (S.events.length > 0 || S.eventSelectMode)) {
    const headChk = S.eventSelectMode
      ? '<th class="check-cell"><input type="checkbox" id="event-select-page" aria-label="全选本页"></th>'
      : '';
    const rows = S.events.length > 0
      ? S.events
          .map((e) => {
            const promptCls = isPromptEv(e) ? ' row-prompt' : '';
            const selected = S.selectedEventIds.has(e.id);
            const selCls = S.eventSelectMode && selected ? ' row-selected' : '';
            const promptChip = isPromptEv(e) ? '<span class="chip amber">身份标记提醒</span>' : '';
            const chkCell = S.eventSelectMode
              ? `<td class="check-cell"><input type="checkbox" data-event-check="${e.id}" aria-label="选择事件 ${e.id}"${selected ? ' checked' : ''}></td>`
              : '';
            return `<tr class="clickable${promptCls}${selCls}" data-action="event-detail" data-id="${e.id}">
        ${chkCell}<td class="time">${esc(fmtDateTime(e.ts_ms))}</td>
        <td class="ev"><b>${esc(eventTitle(e))}</b>${promptChip}</td>
        <td class="name">${personChip(e)}</td>
        <td class="res">${esc(eventResult(e))}</td>
      </tr>`;
          })
          .join('')
      : `<tr><td colspan="${colCount}" class="empty-cell">没有符合筛选条件的事件</td></tr>`;

    const capNotice = S.events.length >= EVENTS_HARD_CAP
      ? '<div class="load-more muted">已达单次加载上限 1000 条，请用筛选缩小范围后查看更早的事件</div>'
      : '';
    const more = S.events.length === 0
      ? ''
      : capNotice || (S.eventsDone
        ? '<div class="load-more muted">已加载全部</div>'
        : `<div class="load-more"><button class="btn" type="button" data-action="load-more-events"${S.eventsLoading ? ' disabled' : ''}>${S.eventsLoading ? '加载中…' : '加载更多'}</button></div>`);
    tableHtml = `<div class="card" style="overflow:hidden">
      <table class="events">
        <thead><tr>${headChk}<th>时间</th><th>事件</th><th>人物</th><th>处理</th></tr></thead>
        <tbody>${rows}</tbody>
      </table>
    </div>
    ${more}`;
  } else if (!S.eventsErr) {
    tableHtml = `<div class="card empty">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6"><path d="M4 6h16M4 12h16M4 18h10"/></svg>
      <b>还没有事件记录</b>监控检测到有人进入时，会在这里留下记录。
    </div>`;
  }

  el.innerHTML = `${filterBar}${batchBar}${errHtml}${tableHtml}`;
  for (const [id, val] of filterDrafts) {
    const next = document.getElementById(id) as HTMLInputElement | HTMLSelectElement | null;
    if (next) next.value = val;
  }
  if (S.eventSelectMode) {
    const hdr = document.getElementById('event-select-page') as HTMLInputElement | null;
    if (hdr) {
      const st = pageSelectionState(S.selectedEventIds, S.events.map((e) => e.id));
      hdr.checked = st.checked;
      hdr.indeterminate = st.indeterminate;
    }
  }
}

// ---------------------------------------------------------------- B3 events batch & storage helpers

function applyEventFilterInputs(): void {
  const kindEl = document.getElementById('event-filter-kind') as HTMLSelectElement | null;
  const fromEl = document.getElementById('event-filter-from') as HTMLInputElement | null;
  const toEl = document.getElementById('event-filter-to') as HTMLInputElement | null;
  const qEl = document.getElementById('event-filter-q') as HTMLInputElement | null;
  const k = kindEl?.value || 'all';
  const next: UiEventFilter = {
    kindCategory: (['all', 'owner', 'family', 'guest', 'known', 'stranger', 'blocked', 'ignored'].includes(k) ? k : 'all') as UiEventFilter['kindCategory'],
    fromDate: fromEl?.value || '',
    toDate: toEl?.value || '',
    query: qEl?.value || '',
  };
  if (!isDateOrderValid(next)) {
    toast('起始日期不能晚于结束日期');
    return;
  }
  S.eventFilter = next;
  S.selectedEventIds.clear();
  S.eventsDone = false;
  void refreshEventsList();
}

function resetEventFilter(): void {
  S.eventFilter = { kindCategory: 'all', fromDate: '', toDate: '', query: '' };
  const kindEl = document.getElementById('event-filter-kind') as HTMLSelectElement | null;
  if (kindEl) kindEl.value = 'all';
  for (const id of ['event-filter-from', 'event-filter-to', 'event-filter-q']) {
    const el = document.getElementById(id) as HTMLInputElement | null;
    if (el) el.value = '';
  }
  S.selectedEventIds.clear();
  S.eventsDone = false;
  void refreshEventsList();
}

function storageStatsBoxInner(): string {
  const st = S.storageStats;
  if (!st) return '<div class="storage-stats-body muted">正在读取存储实况…</div>';
  const lc = st.lastCleanup;
  const lastText = !lc
    ? '尚未执行过自动清理'
    : `${fmtFull(lc.lastRunMs)} · ${lc.trigger === 'auto' ? '自动定时' : '手动执行'} · 清理事件 ${lc.removedEvents} 条 / 文件 ${lc.removedFiles} 个 / 释放 ${esc(fmtBytes(lc.freedBytes))}`;
  return `<div class="storage-stats-body">
    <div class="storage-stats-grid">
      <div><span class="muted">总占用</span><b>${esc(fmtBytes(st.totalBytes))}</b></div>
      <div><span class="muted">照片</span><b>${st.jpgCount} 张（${esc(fmtBytes(st.jpgBytes))}）</b></div>
      <div><span class="muted">录像</span><b>${st.mp4Count} 个（${esc(fmtBytes(st.mp4Bytes))}）</b></div>
      <div><span class="muted">事件总数</span><b>${st.eventCount} 条</b></div>
      <div><span class="muted">孤立照片</span><b>${st.orphanJpgCount} 张（${esc(fmtBytes(st.orphanJpgBytes))}）</b></div>
    </div>
    <div class="set-hint">孤立照片：无对应事件且未被人物样本引用的照片。</div>
    <div class="storage-last-run">上次清理：${lastText}</div>
    <div class="ctl-inline">
      <button class="btn small${S.storageCleanupBusy ? '' : ' danger'}" type="button" data-action="run-storage-cleanup-now"${S.storageCleanupBusy ? ' disabled' : ''}>${S.storageCleanupBusy ? '清理中…' : '立即按规则清理一次'}</button>
      <span class="set-hint">当前规则：保留 ${st.keepDays} 天 / 上限 ${st.maxTotalGb} GB / 最小剩余 ${st.minFreeGb} GB（自动清理${st.autoClean ? '已开启' : '已关闭'}，手动执行不受开关限制）</span>
    </div>
  </div>`;
}

function updateStorageStatsDom(): void {
  const box = document.getElementById('storage-stats-box');
  if (box) box.innerHTML = storageStatsBoxInner();
  const card = document.getElementById('overview-storage-card');
  const st = S.storageStats;
  if (card && st) {
    const v = card.querySelector<HTMLElement>('.v');
    const sub = card.querySelector<HTMLElement>('.s');
    if (v) v.textContent = fmtBytes(st.totalBytes);
    if (sub) sub.textContent = `照片 ${fmtBytes(st.jpgBytes)} · 录像 ${fmtBytes(st.mp4Bytes)}`;
  }
}

async function loadStorageStats(): Promise<void> {
  try {
    S.storageStats = await invoke<StorageStatsDto>('get_storage_stats');
    updateStorageStatsDom();
  } catch (e) {
    console.warn('get_storage_stats failed:', e);
  }
}

function closeModalIfDeletedEvent(deletedIds: ReadonlySet<number>): void {
  if (openMediaEventId != null && deletedIds.has(openMediaEventId) && !$('modal').hidden) {
    closeModal();
  }
}

async function confirmAndDeleteEvents(
  ids: number[],
  opts: { deletePhotos: boolean; deleteVideos: boolean },
): Promise<void> {
  if (deleteConfirmBusy) {
    toast('删除确认已在进行中');
    return;
  }
  deleteConfirmBusy = true;
  try {
    const uniq = Array.from(new Set(ids.filter((n) => Number.isInteger(n) && n > 0)));
    if (uniq.length === 0) {
      toast('请先选择要删除的事件');
      return;
    }
    if (uniq.length > 50000) {
      toast('一次删除事件过多（最多 50000 条），请缩小范围后重试');
      return;
    }
    let preview: DeletePreviewDto;
    try {
      preview = await invoke<DeletePreviewDto>('preview_delete_events', { eventIds: uniq });
    } catch (e) {
      toast(`删除预览失败：${String(e)}`);
      return;
    }
    const confirmBase = buildDeleteConfirmText(preview, opts.deletePhotos, opts.deleteVideos);
    const confirmText = uniq.length > 2000
      ? `${confirmBase}\n本次将分批处理，跨批共享文件以最终实际删除结果为准`
      : confirmBase;
    const ok = await askConfirm('删除事件', confirmText, '移入回收站并删除');
    if (!ok) return;

    const parts: DeleteSummaryPart[] = [];
    const doneIds = new Set<number>();
    let batchErr = '';
    try {
      for (let i = 0; i < uniq.length; i += 2000) {
        const batch = uniq.slice(i, i + 2000);
        const res = await invoke<DeleteSummaryDto>('delete_events', {
          eventIds: batch,
          deletePhotos: opts.deletePhotos,
          deleteVideos: opts.deleteVideos,
        });
        parts.push(res);
        for (const id of batch) doneIds.add(id);
      }
    } catch (e) {
      batchErr = String(e);
    }
    const sum = sumDeleteSummaries(parts);
    closeModalIfDeletedEvent(doneIds);
    if (!batchErr) {
      S.selectedEventIds = toggleManyIds(S.selectedEventIds, uniq, false);
      S.eventSelectMode = false;
      S.selectedEventIds.clear();
    } else {
      for (const id of doneIds) S.selectedEventIds.delete(id);
    }
    if (S.view === 'events') await refreshEventsList();
    await loadStorageStats();
    if (batchErr) {
      toast(`已删除 ${sum.deletedEvents} 条事件后出错：${batchErr}`);
      return;
    }
    let msg = `已删除 ${sum.deletedEvents} 条事件，移入回收站 ${sum.deletedFiles} 个文件（约 ${fmtBytes(sum.bytesMovedToRecycle)}），保留人物引用照片 ${sum.keptReferencedFiles} 张`;
    if (sum.failedFiles > 0) msg += `；另有 ${sum.failedFiles} 个文件未能移入回收站，已保留在磁盘`;
    if (sum.skippedInProgressEvents > 0) msg += `；${sum.skippedInProgressEvents} 条事件因录像进行中已跳过`;
    toast(msg);
  } finally {
    deleteConfirmBusy = false;
  }
}

async function cleanOlderEvents(): Promise<void> {
  const sel = document.getElementById('event-clean-days') as HTMLSelectElement | null;
  const raw = Number(sel?.value || '30');
  const days = raw === 7 || raw === 30 || raw === 90 ? raw : 30;
  try {
    const ids = await invoke<number[]>('list_event_ids', {
      filter: { kindCategory: null, fromTsMs: null, toTsMs: Date.now() - days * 86400_000, query: null },
      limit: 20000,
    });
    if (!ids.length) {
      toast('该时间段内没有可清理的事件');
      return;
    }
    if (ids.length >= 20000) toast('时间段内事件较多，本次仅清理最近 20000 条（可分多次执行）');
    await confirmAndDeleteEvents(ids, { deletePhotos: true, deleteVideos: true });
  } catch (e) {
    toast(`查询待清理事件失败：${String(e)}`);
  }
}

async function selectFilteredEvents(): Promise<void> {
  try {
    const ids = await invoke<number[]>('list_event_ids', {
      filter: buildBackendEventFilter(S.eventFilter),
      limit: 20000,
    });
    S.selectedEventIds = toggleManyIds(S.selectedEventIds, ids, true);
    toast(ids.length >= 20000 ? `已选中 ${ids.length} 条（已达单次上限 20000 条）` : `已选中 ${ids.length} 条事件`);
    renderEvents();
  } catch (e) {
    toast(`查询筛选结果失败：${String(e)}`);
  }
}

async function runStorageCleanupNow(btn: HTMLButtonElement): Promise<void> {
  if (storageCleanupRunBusy || S.storageCleanupBusy) return;
  storageCleanupRunBusy = true;
  try {
    const ok = await askConfirm(
      '立即按规则清理',
      '将立即按当前保留天数与容量上限规则清理存储，直接物理删除文件（不经过回收站、不可恢复）；被人物头像或特征引用的照片会保留。确定执行吗？',
      '立即清理',
    );
    if (!ok) return;
    S.storageCleanupBusy = true;
    btn.disabled = true;
    btn.textContent = '清理中…';
    updateStorageStatsDom();
    try {
      const res = await invoke<CleanupRunDto>('run_auto_cleanup_now');
      if (!res.ran) {
        toast(res.skippedReason || '本次清理未执行');
      } else {
        toast(`本次清理 ${res.removedEvents} 条事件、${res.removedFiles} 个文件，释放约 ${fmtBytes(res.freedBytes)}`);
      }
    } catch (e) {
      toast(`立即清理失败：${String(e)}`);
    } finally {
      S.storageCleanupBusy = false;
      await loadStorageStats();
      updateStorageStatsDom();
    }
  } finally {
    storageCleanupRunBusy = false;
  }
}

async function runB3Selftest(out: Record<string, boolean>, errors: string[]): Promise<void> {
  out.storage_stats_ipc_ok = false;
  out.event_filter_ipc_ok = false;
  out.event_delete_ipc_roundtrip_ok = false;
  out.event_batch_select_ui_ok = false;
  const origView = S.view;
  const origFilter = { ...S.eventFilter };
  const origSelectMode = S.eventSelectMode;
  try {
    try {
      const s = await invoke<StorageStatsDto>('get_storage_stats');
      const set = await invoke<SettingsData>('get_settings');
      await loadStorageStats();
      S.storageStats = s;
      updateStorageStatsDom();
      switchView('overview');
      renderOverview();
      const ovText = $('view-overview').textContent || '';
      switchView('settings');
      renderSettings();
      const setText = $('view-settings').textContent || '';
      out.storage_stats_ipc_ok =
        Number.isFinite(s.totalBytes) &&
        s.totalBytes >= 0 &&
        typeof s.autoClean === 'boolean' &&
        typeof s.eventCount === 'number' &&
        typeof set.storage?.auto_clean === 'boolean' &&
        typeof set.storage?.min_free_gb === 'number' &&
        S.storageStats !== null &&
        !ovText.includes('NaN') &&
        !setText.includes('NaN') &&
        Boolean(document.getElementById('storage-stats-box'));
    } catch (e) {
      errors.push(`B3 存储统计 IPC 自检异常：${String(e)}`);
    }
    if (!out.storage_stats_ipc_ok) errors.push('B3 自检未通过：storage_stats_ipc_ok');

    let diag = '';
    try {
      const evs = await invoke<EventRow[]>('list_events', {
        limit: 50,
        offset: 0,
        filter: { kindCategory: 'stranger', fromTsMs: null, toTsMs: null, query: null },
      });
      const sentinelFilter = { kindCategory: null, fromTsMs: null, toTsMs: null, query: 'SELFTEST_DELETE_ONLY' };
      const ids = await invoke<number[]>('list_event_ids', { filter: sentinelFilter, limit: 20000 });
      const none = await invoke<number[]>('list_event_ids', {
        filter: { kindCategory: null, fromTsMs: null, toTsMs: null, query: 'NO_MATCH_SELFTEST_999' },
        limit: 20000,
      });
      const dated = await invoke<EventRow[]>('list_events', {
        limit: 10,
        offset: 0,
        filter: buildBackendEventFilter({ kindCategory: 'all', fromDate: '2020-01-01', toDate: '2099-12-31', query: '' }),
      });
      out.event_filter_ipc_ok =
        Array.isArray(evs) &&
        evs.length > 0 &&
        evs.every((ev) => ev.kind.startsWith('stranger')) &&
        Array.isArray(ids) &&
        ids.length === 2 &&
        Array.isArray(none) &&
        none.length === 0 &&
        Array.isArray(dated);

      if (ids.length === 2) {
        const preview = await invoke<DeletePreviewDto>('preview_delete_events', { eventIds: ids });
        const del = await invoke<DeleteSummaryDto>('delete_events', {
          eventIds: ids,
          deletePhotos: true,
          deleteVideos: true,
        });
        const after = await invoke<number[]>('list_event_ids', { filter: sentinelFilter, limit: 20000 });
        out.event_delete_ipc_roundtrip_ok =
          preview.foundEvents === 2 &&
          preview.deletableEvents === 2 &&
          preview.photoCount === 1 &&
          preview.keptReferencedPhotos === 0 &&
          del.deletedEvents === 2 &&
          del.deletedFiles === 1 &&
          del.failedFiles === 0 &&
          Array.isArray(after) &&
          after.length === 0;
        diag = `preview=${JSON.stringify(preview)} del=${JSON.stringify(del)} after=${JSON.stringify(after)}`;
      }
    } catch (e) {
      errors.push(`B3 筛选/删除 IPC 自检异常：${String(e)}`);
    }
    if (!out.event_filter_ipc_ok) errors.push('B3 自检未通过：event_filter_ipc_ok（需使用本批注入哨兵事件的 fixture）');
    if (!out.event_delete_ipc_roundtrip_ok) errors.push(`B3 自检未通过：event_delete_ipc_roundtrip_ok ${diag}`);

    try {
      S.eventFilter = { kindCategory: 'all', fromDate: '', toDate: '', query: '' };
      S.selectedEventIds.clear();
      S.eventSelectMode = false;
      closeModal();
      switchView('events');
      for (let i = 0; i < 80 && S.eventsLoading; i++) await new Promise((r) => window.setTimeout(r, 25));
      await refreshEventsList();
      renderEvents();
      await nextFrame();
      const toggleBtn = document.querySelector<HTMLButtonElement>('[data-action="events-toggle-select"]');
      toggleBtn?.click();
      const pageIds = S.events.map((e) => e.id);
      const firstChk = document.querySelector<HTMLInputElement>('[data-event-check]');
      const draftSentinel = 'B3未提交草稿哨兵';
      const qBefore = document.getElementById('event-filter-q') as HTMLInputElement | null;
      if (qBefore) qBefore.value = draftSentinel;
      let oneOk = false;
      let pageOk = false;
      if (firstChk && pageIds.length > 0) {
        const firstId = Number(firstChk.dataset.eventCheck);
        firstChk.click();
        const qAfter = document.getElementById('event-filter-q') as HTMLInputElement | null;
        const draftKept = qAfter?.value === draftSentinel && S.eventFilter.query === '';
        oneOk =
          draftKept &&
          S.selectedEventIds.has(firstId) &&
          S.selectedEventIds.size === 1 &&
          ($('event-selected-count')?.textContent || '').includes('1') &&
          $('modal').hidden === true &&
          $('confirm-modal').hidden === true;
        const hdr = document.getElementById('event-select-page') as HTMLInputElement | null;
        hdr?.click();
        pageOk = pageSelectionState(S.selectedEventIds, pageIds).checked === true && S.selectedEventIds.size === pageIds.length;
      }
      const qClear = document.getElementById('event-filter-q') as HTMLInputElement | null;
      if (qClear) qClear.value = '';
      const exitBtn = document.querySelector<HTMLButtonElement>('[data-action="events-toggle-select"]');
      exitBtn?.click();
      renderEvents();
      const exited =
        S.eventSelectMode === false &&
        S.selectedEventIds.size === 0 &&
        !document.querySelector('[data-event-check]') &&
        $('modal').hidden === true;
      out.event_batch_select_ui_ok = Boolean(toggleBtn && oneOk && pageOk && exited);
    } catch (e) {
      errors.push(`B3 批量选择 UI 自检异常：${String(e)}`);
    }
    if (!out.event_batch_select_ui_ok) errors.push('B3 自检未通过：event_batch_select_ui_ok');
  } catch (e) {
    errors.push(`B3 自检协调异常：${String(e)}`);
  } finally {
    closeModal();
    S.eventFilter = origFilter;
    S.selectedEventIds.clear();
    S.eventSelectMode = false;
    switchView(origView);
    for (let i = 0; i < 80 && S.eventsLoading; i++) await new Promise((r) => window.setTimeout(r, 25));
    if (origView === 'events') await refreshEventsList();
    renderAll();
  }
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
  el.innerHTML = `${html}<div class="load-more muted">相册仅显示最近 ${CAPTURE_LIMIT} 张抓拍，更早的照片仍按保留策略留存于磁盘</div>`;
  hookImgFallbacks(el);
}

// ---------------------------------------------------------------- people page (P3c)

const PERSON_CHIP: Record<string, { cls: string; text: string }> = {
  owner: { cls: 'green', text: '本人' },
  family: { cls: 'blue', text: '家人' },
  guest: { cls: 'blue', text: '访客' },
  known: { cls: 'blue', text: '熟人' },
  stranger: { cls: 'amber', text: '待辨认' },
  ignored: { cls: 'gray', text: '已忽略' },
  blocked: { cls: 'red', text: '已拉黑' },
};

function personFilterKey(kind: string): 'owner' | 'known' | 'pending' | 'other' {
  if (kind === 'owner') return 'owner';
  if (kind === 'family' || kind === 'guest' || kind === 'known') return 'known';
  if (kind === 'stranger') return 'pending';
  return 'other'; // ignored / blocked 不混入待辨认，仅在「全部」可见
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
  else if (p.kind === 'family' || p.kind === 'guest' || p.kind === 'known') sub = `已标记为${PERSON_CHIP[p.kind].text} · 出现 ${p.hits} 次 · 最近 ${fmtShort(p.last_seen)}`;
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
  if (p.kind === 'family' || p.kind === 'guest' || p.kind === 'known') {
    actions.push(`<button class="btn primary small" type="button" data-action="open-mark" data-person-id="${p.person_id}">修改身份</button>`);
    actions.push(`<button class="btn ghost small" type="button" data-action="open-mark" data-person-id="${p.person_id}">增强特征</button>`);
  } else if (p.kind === 'owner') {
    actions.push(`<button class="btn ghost small" type="button" data-action="open-mark" data-person-id="${p.person_id}">增强特征</button>`);
  } else if (p.kind === 'ignored' || p.kind === 'blocked') {
    actions.push(`<button class="btn small" type="button" data-action="restore-person" data-person-id="${p.person_id}">恢复为待辨认</button>`);
  }
  if (p.recent_embedding_id != null) {
    actions.push(`<button class="btn ghost small" type="button" data-action="split-person" data-person-id="${p.person_id}" data-embedding-id="${p.recent_embedding_id}">拆分最近一次</button>`);
  }
  const actionsHtml = actions.length ? `<div class="btn-row">${actions.join('')}</div>` : '';
  return `<div class="card person${p.kind === 'stranger' ? ' pending' : ''}" data-person-card="1" data-kind="${esc(p.kind)}" data-person-id="${p.person_id}" data-cluster-id="${p.cluster_id}">
    <div class="person-head">
      <div class="avatar ${avatarCls}">${face}</div>
      <div>
        <p class="name">${esc(label)}<span class="pd-card-more">详情 ›</span></p>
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
      const text = k === 'all' ? '全部' : k === 'owner' ? '本人' : k === 'known' ? '亲友' : '待辨认';
      return `<button type="button" class="${f === k ? 'on' : ''}" data-action="people-filter" data-filter="${k}">${text}</button>`;
    })
    .join('');

  const cards: string[] = [];
  const hasOwnerCard = people.some((p) => p.kind === 'owner');
  if (owner?.registered && !hasOwnerCard && (f === 'all' || f === 'owner')) {
    const initial = (owner.name || '本').slice(0, 1).toUpperCase();
    cards.push(`<div class="card person" data-kind="owner" data-owner-card="1" style="cursor:pointer">
      <div class="person-head">
        <div class="avatar">${esc(initial)}</div>
        <div>
          <p class="name">${esc(owner.name || '本人')}<span class="pd-card-more">详情 ›</span></p>
          <p class="sub">已注册 · ${owner.templates_count} 个模板（含暗光模板）</p>
        </div>
      </div>
      <div class="chips"><span class="chip green">本人</span></div>
      <div class="btn-row"><button class="btn ghost small" type="button" data-action="open-owner-detail">照片与语音设置</button></div>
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
  const nonOwnerPeopleCount = people.filter((p) => p.kind !== 'owner').length;
  el.innerHTML = `<div class="people-toolbar">
      <div class="seg" id="people-seg">${seg}</div>
      <span class="muted">${esc(peopleSummaryText(nonOwnerPeopleCount, Boolean(owner?.registered), owner?.name, pending))}</span>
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

function openMarkModal(p: PersonCard, suggestedName?: string): void {
  S.markTarget = p;
  const sub =
    p.kind === 'owner'
      ? `为本人${p.name ? `「${p.name}」` : ''}增强特征`
      : (p.kind === 'family' || p.kind === 'guest' || p.kind === 'known') && p.name
        ? `为「${p.name}」增强特征 / 修改身份`
        : p.kind === 'ignored' || p.kind === 'blocked'
          ? `为已标记人物 #${p.person_id} 修改身份`
          : `为待辨认人物 #${p.person_id} 标记称呼`;
  $('mark-modal-sub').textContent = `${sub} · 出现 ${p.hits} 次`;
  const initialKind = (['owner', 'family', 'guest', 'known'].includes(p.kind) ? p.kind : 'guest') as string;
  const kindSel = $('mark-kind') as HTMLSelectElement;
  kindSel.value = initialKind;
  syncMarkKind();
  if (initialKind !== 'owner') {
    ($('mark-name') as HTMLInputElement).value = suggestedName !== undefined ? suggestedName : (p.name || '');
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

async function doPersonAction(p: PersonCard, action: 'ignore' | 'block' | 'split' | 'restore', embeddingId?: number): Promise<void> {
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
  storage_min_free_gb: [0, 1000, '允许 0–1000 之间的数字'],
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
    case 'notify_wxpusher_uid':
      return s.notify.wxpusher.uid ?? '';
    case 'notify_wxpusher_events':
      return s.notify.wxpusher.events;
    case 'notify_serverchan_events':
      return s.notify.serverchan.events;
    case 'snapshot_keep_days':
      return s.snapshot.keep_days;
    case 'storage_max_total_gb':
      return s.storage.max_total_gb;
    case 'storage_auto_clean':
      return s.storage.auto_clean;
    case 'storage_min_free_gb':
      return s.storage.min_free_gb;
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
    if (t !== '' && t.includes('***')) return '地址含掩码 ***，请粘贴完整地址（含完整密码）或留空清空';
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
      <div class="ctl-inline"><label class="switch"><input type="checkbox" id="f-${key}" data-key="${key}"${checked ? ' checked' : ''}> ${checked ? '开启' : '关闭'}</label></div>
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
    statusHtml += `<div class="update-progress"><span class="set-hint">安装程序已启动，覆盖安装期间界面与监控会被短暂关闭；安装成功后将自动重新打开界面（若主动停止过监控则保持停止）</span></div>`;
  } else if (p?.status === 'error') {
    statusHtml += `<div class="update-progress"><span class="update-err">下载失败：${esc(p.error || '未知错误')}</span></div>`;
  }
  if (S.updateActionErr) statusHtml += `<span class="update-err">${esc(S.updateActionErr)}</span>`;

  const isPortable = S.appInfo?.installed_layout === false;
  if (isPortable) {
    statusHtml += `<div class="set-hint">当前为绿色便携版，请下载新版 zip 手动解压覆盖（后端亦已禁用安装器一键更新）。请在 GitHub Releases 页面下载对应版本 zip 包。</div>`;
  }
  const autoUpdText = S.settings?.update_enabled
    ? '后台自动检查更新：开启；手动「检查更新」按钮不受影响'
    : '后台自动检查更新：关闭（可在 config.yaml 的 update.enabled 开启）；手动「检查更新」按钮不受影响';
  const showDownload = !isPortable && !!info && info.has_update && !downloading && !installing;
  const downloadLabel = p?.status === 'error' || S.updateActionErr ? '重试下载并安装' : '下载并安装';
  return `<div class="lab">软件更新</div>
    <div class="ctl">
      <div class="ctl-inline">
        <span class="set-hint">当前版本 v${esc(cur || '—')}</span>
        <button class="btn small" type="button" data-action="check-update"${S.updateChecking ? ' disabled' : ''}>${S.updateChecking ? '检查中…' : '检查更新'}</button>
        ${showDownload ? `<button class="btn small primary" type="button" data-action="download-update">${downloadLabel}</button>` : ''}
      </div>
      ${statusHtml}
      <div class="set-hint">${esc(autoUpdText)}</div>
    </div>`;
}

type UpdateBadgeModel = ReturnType<typeof updateBadgeModel>;

function applyBadgeModelTo(el: HTMLButtonElement, model: UpdateBadgeModel): void {
  el.hidden = !model.showBadge;
  el.textContent = model.badgeText;
  el.title = model.title;
}

function currentSidebarBadgeModel(): UpdateBadgeModel {
  const cur = S.appInfo?.version || S.settings?.version || '';
  return updateBadgeModel({
    currentVersion: cur,
    hasUpdate: S.updateInfo ? !!S.updateInfo.has_update : S.updateDot,
    latestVersion: S.updateInfo?.latest_version,
    collapsed: sidebarCollapsed,
  });
}

function syncUpdateBadge(): void {
  const model = currentSidebarBadgeModel();
  const badge = document.getElementById('sidebar-update-badge') as HTMLButtonElement | null;
  if (badge) applyBadgeModelTo(badge, model);
  const entry = document.getElementById('sidebar-update-entry');
  if (entry) entry.title = model.title;
  const miniDot = document.getElementById('sidebar-update-mini-dot');
  if (miniDot) miniDot.hidden = !model.showBadge;
  const ver = document.getElementById('sidebar-version');
  if (ver) ver.title = model.title;
  const modalSub = document.getElementById('update-modal-sub');
  if (modalSub) {
    const cur = S.appInfo?.version || S.settings?.version || '—';
    modalSub.textContent =
      model.showBadge && S.updateInfo
        ? `当前版本 ${cur} → 新版本 ${S.updateInfo.latest_version}`
        : `当前版本 ${cur} · ${S.updateChecking ? '正在检查更新…' : S.updateInfo ? '当前已是最新版本' : '点击「检查更新」查询新版本'}`;
  }
}

function refreshUpdateBlock(): void {
  const el = document.getElementById('update-block');
  if (el) el.innerHTML = updateBlockInner();
  const modalEl = document.getElementById('update-block-modal');
  if (modalEl) modalEl.innerHTML = updateBlockInner();
  syncUpdateBadge();
  syncNavDot();
}

function openUpdateModal(): void {
  const m = $('update-modal');
  m.hidden = false;
  refreshUpdateBlock();
}

function closeUpdateModal(): void {
  $('update-modal').hidden = true;
  // 仅关闭弹层：后台下载轮询与 update-progress 监听保持运行
}

function openVersionEntry(): void {
  const hasUpdate = S.updateInfo ? !!S.updateInfo.has_update : S.updateDot;
  if (hasUpdate) {
    openUpdateModal();
    return;
  }
  switchView('settings');
  window.setTimeout(() => {
    const block = document.getElementById('update-block');
    if (!block) return;
    block.scrollIntoView({ block: 'center', behavior: 'smooth' });
    block.classList.add('update-highlight');
    window.setTimeout(() => block.classList.remove('update-highlight'), 1600);
  }, 60);
}

function autostartRowHtml(): string {
  const auto = S.autostart;
  const autoLabel = S.autostartBusy
    ? '处理中…'
    : !auto
      ? '读取中…'
      : auto.message === '读取开机自启失败'
        ? '读取失败'
        : auto.enabled
          ? '已开启（点击关闭）'
          : '已关闭（点击开启）';
  const autoHint = auto?.error
    ? `${auto.message ? `${auto.message}：` : '错误：'}${auto.error}`
    : auto?.ok
      ? `当前用户启动项（${auto.key || 'HKCU Run'}）`
      : auto?.message || '';
  const watchdogText = auto && (auto.ok || auto.watchdog_error)
    ? `${auto.watchdog_enabled ? '看门狗：已启用' : '看门狗：未启用'}${auto.watchdog_error ? ` · ${auto.watchdog_error}` : ''}`
    : '';
  return `<div class="set-row" id="autostart-row">
      <div class="lab">开机自启与崩溃守护</div>
      <div class="ctl">
        <div class="ctl-inline">
          <button class="btn small${auto?.enabled ? ' primary' : ''}" type="button" data-action="toggle-autostart"${S.autostartBusy ? ' disabled' : ''}>${esc(autoLabel)}</button>
          <span class="set-hint">${esc(autoHint)}</span>
        </div>
        ${watchdogText ? `<span class="set-hint">${esc(watchdogText)}</span>` : ''}
      </div>
    </div>`;
}

/// 只局部刷新开机自启行 DOM，避免整页 renderSettings 丢失其它设置组未保存草稿。
function refreshAutostartRow(): void {
  const row = document.getElementById('autostart-row');
  if (row) {
    row.outerHTML = autostartRowHtml();
  } else {
    renderSettings();
  }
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
  const statusText = `${info.text}${st?.dry_run ? ' · 不推送（--dry-run）' : ''}${st?.heartbeat_age_seconds != null ? ` · 心跳 ${ageText()}` : ''}${st?.paused ? ' · 已暂停' : ''}`;

  // ---- 监控
  const monitorRows = `<div class="set-row">
      <div class="lab">监控状态</div>
      <div class="ctl">
        <div class="ctl-inline">
          <span class="status-badge"><i class="dot${info.cls === 'online' ? '' : ' ' + info.cls}"></i>${esc(statusText)}</span>
          <button class="btn small primary" type="button" data-action="start-monitor"${S.controlBusy ? ' disabled' : ''}>启动监控</button>
          <button class="btn small" type="button" data-action="stop-monitor"${S.controlBusy ? ' disabled' : ''}>停止监控</button>
        </div>
        <span class="set-hint">「启动监控」运行真实推送监控（不传 --dry-run，会真实联网推送通知）；如需不推送的演示模式，请用命令行 --dry-run 启动。停止不会删除已有抓拍；修改监控参数需重启监控生效。</span>
      </div>
    </div>
    <div class="set-row"><div class="lab">数据根</div><div class="val">${esc(s.root)}</div></div>
    <div class="set-row"><div class="lab">配置文件</div><div class="val">${esc(s.config_path)}${s.config_loaded ? '' : ''}</div></div>
    ${inputRow('摄像头编号', 'camera_index', 'number', s.camera.index, { narrow: true, hint: '本机摄像头序号，0 通常是第一个' })}
    <div class="set-row">
      <div class="lab">摄像头来源</div>
      <div class="ctl">
        <div class="ctl-inline">
          <input type="text" data-key="camera_source" value="${esc(s.camera.source ?? '')}" placeholder="${esc('留空 = 使用上面的编号；可填 rtsp:// 或本地视频路径')}" class="">
          <button class="btn small" type="button" id="camera-source-probe-btn" data-action="probe-camera-source">测试当前来源</button>
        </div>
        <span class="set-hint">密码显示为 *** 仅为预览；若需修改地址任何部分，请粘贴完整新地址；原样保存不会覆盖</span>
        <small class="field-err" data-err-for="camera_source"></small>
        <span class="set-hint" id="camera-source-probe-msg"></span>
      </div>
    </div>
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
    ${checkboxRow('启用自动清理', 'storage_auto_clean', s.storage.auto_clean, '监控后台定时执行；按保留天数与容量上限物理删除最旧文件（不经回收站），人物头像/识别样本引用的照片自动保留')}
    ${inputRow('抓拍保留天数', 'snapshot_keep_days', 'number', s.snapshot.keep_days, { narrow: true, hint: '1–365 天，到期后由后台清理（保留人物引用照片）' })}
    ${inputRow('容量上限（GB）', 'storage_max_total_gb', 'number', s.storage.max_total_gb, { step: '0.5', narrow: true, hint: '1–1000 GB，超出后按最旧优先清理（物理删除）' })}
    ${inputRow('最小剩余空间（GB）', 'storage_min_free_gb', 'number', s.storage.min_free_gb, { step: '0.5', narrow: true, hint: '0–1000 GB，磁盘剩余空间低于此值时按最旧优先清理；0 表示不按剩余空间触发' })}
    ${inputRow('预录秒数', 'record_pre_roll_seconds', 'number', s.record.pre_roll_seconds, { narrow: true, hint: '0–30 秒，把触发前的画面也录进去' })}
    ${inputRow('单段最长录像（秒）', 'record_max_seconds', 'number', s.record.max_seconds, { narrow: true, hint: '10–600 秒' })}
    <div id="storage-stats-box" class="storage-stats-box">${storageStatsBoxInner()}</div>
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
  const hb = s.heartbeat;
  // T9：外部心跳未配置（显式关闭）时如实显示「已关闭」，不残留旧上报结果
  const hbLastRow = !hb.url_set
    ? `<div class="set-row">
        <div class="lab">外部心跳状态</div>
        <div class="ctl"><span class="val">已关闭（未配置外部心跳）</span></div>
      </div>`
    : hb.last_ping_at
      ? `<div class="set-row">
        <div class="lab">外部心跳上次上报</div>
        <div class="ctl">
          <span class="val">${hb.last_ping_ok ? '成功' : '失败'} · ${esc(fmtIsoLocal(hb.last_ping_at))}</span>
          ${hb.last_ping_error ? `<small class="field-err">${esc(hb.last_ping_error)}</small>` : ''}
        </div>
      </div>`
      : '';

  const systemRows = `<div class="set-row">
      <div class="lab">外部心跳上报（可选）</div>
      <div class="ctl">
        <span class="val">${hb.url_set ? esc(hb.url_masked) : '未设置'}</span>
        <div class="ctl-inline"><input type="text" data-key="monitor_heartbeat_url" value="" placeholder="${esc(hb.url_set ? hb.url_masked : 'https://hc-ping.com/<uuid>')}" autocomplete="off"></div>
        <span class="set-hint">URL 可能含 token，只显示掩码；清空输入框并保存 = 显式关闭外部心跳（同时清除上次上报记录）；保持掩码则不覆盖已有值。修改后需重启监控生效。</span>
        <small class="field-err" data-err-for="monitor_heartbeat_url"></small>
      </div>
    </div>
    <div class="set-note">本地运行心跳每 1 秒自动刷新，用于界面在线判定（已生效，无需配置）。配置外部 URL 后，guardian 每 N 分钟向该地址发送一次 GET 请求用于外部报活（如 healthchecks.io）；清空 URL 并保存即可显式关闭，间隔参数改动需重启监控生效。</div>
    ${inputRow('心跳间隔（分钟）', 'heartbeat_interval_minutes', 'number', hb.interval_minutes, { narrow: true, hint: '1–1440 分钟' })}
    ${hbLastRow}
    ${autostartRowHtml()}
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
      if (t.includes('***')) return;
      // monitor_heartbeat_url 例外：显式清空 = 关闭外部心跳，需要提交空串（T9）
      if (t === '' && key !== 'monitor_heartbeat_url') return;
      if (t !== '' && t === baselineFor(key, s)) return;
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
    void loadStorageStats();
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

export function resolveAutostartEnabledAfterAction(actionEnabled: boolean, statusOk: boolean, statusEnabled: unknown): boolean {
  return statusOk && typeof statusEnabled === 'boolean' ? statusEnabled : actionEnabled;
}

async function doToggleAutostart(): Promise<void> {
  if (S.autostartBusy) return;
  const cur = !!(S.autostart && S.autostart.enabled);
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
  refreshAutostartRow();
  try {
    const res = await invoke<AutostartResult>('set_autostart', { enable: target });
    if (res.ok) {
      S.autostart = res;
      toast(res.message || (target ? '开机自启已开启' : '开机自启已关闭'));
    } else {
      const msg = res.message || '部分自启设置未生效';
      const baseToast = `自启设置未完全成功：${res.error && !msg.includes(res.error) ? `${msg}（${res.error}）` : msg}`;
      // 按真实注册表状态重查一次自启开关；只有 statusOk 时才采信 status.enabled，否则保留本次操作返回
      let refreshed: AutostartResult | null = null;
      let statusOk = false;
      try {
        const st = await invoke<AutostartResult>('autostart_status');
        refreshed = st || null;
        statusOk = !!(st && st.ok);
      } catch {
        statusOk = false;
      }
      const enabled = resolveAutostartEnabledAfterAction(res.enabled, statusOk, refreshed ? refreshed.enabled : undefined);
      S.autostart = statusOk && refreshed
        ? {
            ...res,
            enabled,
            ok: false,
            key: refreshed.key || res.key,
            watchdog_enabled: refreshed.watchdog_enabled ?? res.watchdog_enabled,
          }
        : { ...res, enabled, ok: false, message: `${msg}（自启状态刷新失败，以本次操作结果为准）` };
      toast(
        statusOk
          ? baseToast
          : `${baseToast}；自启状态刷新失败，开关以本次操作结果为准（${enabled ? '启动项已开启' : '启动项未开启'}）`,
      );
    }
  } catch (e) {
    toast(`自启操作失败：${String(e)}`);
    try {
      S.autostart = await invoke<AutostartResult>('autostart_status');
    } catch {
      // 保留原状态，仅提示失败
    }
  } finally {
    S.autostartBusy = false;
    refreshAutostartRow();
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
    // 后端写 marker 并拉起安装器后立即返回，不主动退出 UI；覆盖期间由 NSIS 结束本进程并在装完后凭 marker 拉起界面
    refreshUpdateBlock();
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
  // 后台静默自动检查受 config.yaml update.enabled 控制（默认关闭，不静默联网）；手动按钮不受影响
  if (!manual && !S.settings?.update_enabled) return;
  S.updateChecking = true;
  S.updateErr = '';
  refreshUpdateBlock();
  try {
    const info = await invoke<UpdateInfo>('check_update');
    S.updateInfo = info;
    S.updateErr = '';
    S.updateDot = info.has_update;
    if (!manual && info.has_update) {
      let lastToasted = '';
      try {
        lastToasted = localStorage.getItem('rw-update-toasted-version') || '';
      } catch {
        lastToasted = '';
      }
      if (shouldToastAutoUpdate(info.has_update, info.latest_version, lastToasted)) {
        try {
          localStorage.setItem('rw-update-toasted-version', info.latest_version);
        } catch {
          /* storage unavailable */
        }
        toast(`发现新版本 v${info.latest_version}，点击左下角版本提示更新`);
      }
    } else if (manual && !info.has_update) {
      toast('当前已是最新版本');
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
    `将下载 v${info.latest_version} 安装包${info.asset_size ? `（${fmtBytes(info.asset_size)}）` : ''}，下载校验通过后自动启动安装程序。安装程序已启动后，覆盖安装期间界面与监控会被短暂关闭；安装成功后将自动重新打开界面（若主动停止过监控则保持停止）。`,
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
      expected_sha256: info.sha256 ?? null,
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
    const draft = W.cameraSource.trim();
    const args: Record<string, unknown> = draft ? { device: null, source: draft } : { device: W.cameraIndex, source: null };
    const res = await invoke<ProbeCameraResult>('probe_camera', args);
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
    const draft = W.cameraSource.trim();
    const args: Record<string, unknown> = draft ? { device: null, source: draft } : { device: W.cameraIndex, source: null };
    const res = await invoke<ProbeCameraResult>('probe_camera', args);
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
let updateAutoTimer: number | undefined;
type CameraSourceProbeDecision =
  | { kind: 'ipc'; args: Record<string, unknown> }
  | { kind: 'block'; message: string };

const CAMERA_SOURCE_MASK_HINT = '地址含掩码 ***，请粘贴完整摄像头地址后再测试';

function cameraSourceProbeRequest(
  draftRaw: string,
  savedSource: string | null | undefined,
  inputIndexRaw: string,
  savedIndex: number,
): CameraSourceProbeDecision {
  const draft = draftRaw.trim();
  const base = (savedSource ?? '').trim();
  if (draft !== '' && draft === base) {
    return { kind: 'ipc', args: { device: null, source: null } };
  }
  if (draft !== base && draft.includes('***')) {
    return { kind: 'block', message: CAMERA_SOURCE_MASK_HINT };
  }
  if (draft !== '') {
    return { kind: 'ipc', args: { device: null, source: draft } };
  }
  const rawIdx = inputIndexRaw.trim();
  const n = rawIdx !== '' ? Number(rawIdx) : NaN;
  const dev = Number.isFinite(n) && n >= 0 ? Math.floor(n) : savedIndex;
  return { kind: 'ipc', args: { device: dev, source: null } };
}

let sourceProbeBusy = false;

async function probeCameraSourceDraft(btn: HTMLElement): Promise<void> {
  if (sourceProbeBusy) return;
  const group = btn.closest('.set-group') || document;
  const srcEl = group.querySelector<HTMLInputElement>('[data-key="camera_source"]');
  const idxEl = group.querySelector<HTMLInputElement>('[data-key="camera_index"]');
  const msgEl = document.getElementById('camera-source-probe-msg');
  const decision = cameraSourceProbeRequest(
    srcEl?.value || '',
    S.settings?.camera?.source,
    idxEl?.value || '',
    S.settings?.camera.index ?? 0,
  );
  if (decision.kind === 'block') {
    if (msgEl) msgEl.textContent = decision.message;
    toast(decision.message);
    return;
  }
  const args = decision.args;
  sourceProbeBusy = true;
  const btnEl = btn as HTMLButtonElement;
  btnEl.disabled = true;
  btnEl.textContent = '测试中…';
  if (msgEl) msgEl.textContent = '正在按当前来源抓图测试…';
  try {
    const res = await invoke<ProbeCameraResult>('probe_camera', args);
    if (res.ok) {
      if (msgEl) msgEl.textContent = `画面正常（预览图已生成${res.image_path ? '：' + res.image_path : ''}）`;
      toast('当前来源测试成功');
    } else {
      if (msgEl) msgEl.textContent = `测试失败：${res.error || res.message || '未知原因'}`;
      toast('当前来源测试失败');
    }
  } catch (e) {
    if (msgEl) msgEl.textContent = `测试失败：${String(e)}`;
  } finally {
    sourceProbeBusy = false;
    btnEl.disabled = false;
    btnEl.textContent = '测试当前来源';
  }
}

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

function openMedia(o: { jpg: string; mp4: string; title: string; sub: string; eventId?: number }): void {
  openMediaEventId = o.eventId ?? null;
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
    o.eventId != null
      ? `<button class="btn danger small" type="button" data-action="delete-single-event" data-event-id="${o.eventId}">删除此事件</button>`
      : ''
  }${
    o.mp4
      ? `<button class="btn" type="button" data-action="open-system" data-path="${esc(o.mp4)}">用系统播放器打开</button>`
      : ''
  }<button class="btn primary" type="button" data-action="close-modal">关闭</button>`;
  modal.hidden = false;
}

function closeModal(): void {
  openMediaEventId = null;
  const modal = $('modal');
  modal.hidden = true;
  $('modal-body').innerHTML = '';
}

// ---------------------------------------------------------------- person detail drawer (B2b)

type PersonSampleDto = {
  facePath: string;
  quality: number;
  source: string;
  createdAt: number;
  isBestFace: boolean;
  eventId: number | null;
};

type PersonDetailDto = {
  personId: number;
  clusterId: number;
  name: string;
  rawName: string | null;
  kind: string;
  kindCategory: string;
  hits: number;
  firstSeen: number;
  lastSeen: number;
  bestFacePath: string | null;
  avatarLocked: boolean;
  sampleTotal: number;
  samples: PersonSampleDto[];
  templateCount: number;
  templateKinds: string[];
};

type PersonVoiceRuleView = {
  isOverride: boolean;
  text: string;
  cooldownSeconds: number | null;
  enabled: boolean;
  effectiveText: string;
  defaultText: string;
};

type VoiceSelector = { name: string | null; kind: string; clusterId: number | null };

const PD = {
  currentPersonKey: null as string | null,
  requestSeq: 0,
  detail: null as PersonDetailDto | null,
  voiceRule: null as PersonVoiceRuleView | null,
  previewIndex: 0,
};

function kindCategoryFor(kind: string): string {
  if (['owner', 'family', 'guest', 'known', 'stranger', 'ignored', 'blocked'].includes(kind)) return kind;
  return kind || 'stranger';
}

function kindChipInfo(kind: string): { cls: string; text: string } {
  return PERSON_CHIP[kind] || { cls: 'gray', text: kind || '人物' };
}

function voiceKindLabel(d: PersonDetailDto): string {
  if (d.kindCategory === 'owner') return '本人';
  if (d.kindCategory === 'family') return '家人';
  if (d.kindCategory === 'guest') return '访客';
  if (d.kindCategory === 'known') return '熟人';
  if (d.kindCategory === 'stranger') return '陌生人';
  return kindChipInfo(d.kind).text;
}

function personVoiceSelector(d: PersonDetailDto): VoiceSelector {
  const raw = (d.rawName || '').trim();
  if (raw) return { name: raw, kind: d.kindCategory || 'stranger', clusterId: null };
  return { name: null, kind: d.kindCategory || 'stranger', clusterId: d.clusterId };
}

function applyVoiceRuleView(view: PersonVoiceRuleView, fillInputs: boolean): void {
  const textEl = $('pd-voice-text') as HTMLTextAreaElement;
  const cdEl = $('pd-voice-cooldown') as HTMLInputElement;
  const enEl = $('pd-voice-enabled') as HTMLInputElement;
  if (fillInputs || document.activeElement !== textEl) textEl.value = view.text || '';
  if (fillInputs || document.activeElement !== cdEl) {
    cdEl.value = view.cooldownSeconds == null ? '' : String(view.cooldownSeconds);
  }
  if (fillInputs || document.activeElement !== enEl) enEl.checked = Boolean(view.enabled);
  applyVoiceRuleLabels(view);
}

function applyVoiceRuleLabels(view: PersonVoiceRuleView): void {
  ($('pd-voice-text') as HTMLTextAreaElement).placeholder = view.defaultText || '';
  $('pd-voice-status').textContent = `当前生效文案：「${view.effectiveText || '（空）'}」 · ${view.isOverride ? '当前为个人专属设置' : '当前沿用默认文案'}`;
}

function readVoiceFormCooldown(): number | null | undefined {
  const raw = ($('pd-voice-cooldown') as HTMLInputElement).value.trim();
  if (!raw) return null;
  const n = Number(raw);
  if (!Number.isInteger(n) || n < 0 || n > 3600) return undefined;
  return n;
}

function closePersonPhotoPreview(): void {
  $('person-photo-preview').hidden = true;
}

function closePersonDetail(): void {
  closePersonPhotoPreview();
  PD.requestSeq += 1;
  $('person-drawer').hidden = true;
  PD.currentPersonKey = null;
  PD.detail = null;
  PD.voiceRule = null;
}

function renderPersonDetail(d: PersonDetailDto, opts?: { refreshInputs?: boolean }): void {
  const refreshInputs = opts?.refreshInputs !== false;
  const isSilentKind = d.kindCategory === 'ignored' || d.kindCategory === 'blocked';
  if (isSilentKind) PD.voiceRule = null;
  PD.detail = d;
  const chip = kindChipInfo(d.kind);
  $('pd-display-name').textContent = d.name;
  const chipEl = $('pd-kind-chip');
  chipEl.className = `chip ${chip.cls}`;
  chipEl.textContent = chip.text;

  const av = $('pd-avatar');
  const initial = (d.rawName || d.name || '人').slice(0, 1).toUpperCase();
  if (d.bestFacePath) {
    av.innerHTML = `<img src="${esc(src(d.bestFacePath))}" alt="">`;
    const avImg = av.querySelector('img');
    avImg?.addEventListener('error', () => {
      av.textContent = initial;
    });
  } else {
    av.textContent = initial;
  }

  const hasCluster = personDetailHasCluster(d);
  const nameInput = $('pd-name-input') as HTMLInputElement;
  if (refreshInputs) nameInput.value = d.rawName || '';

  ($('pd-name-edit') as HTMLElement).style.display = hasCluster ? '' : 'none';
  ($('pd-name-save') as HTMLButtonElement).textContent =
    d.kindCategory === 'stranger' && !(d.rawName || '').trim() ? '标记身份' : '保存名称';
  const lockEl = $('pd-avatar-lock') as HTMLInputElement;
  const lockLabel = lockEl.closest('label');
  if (lockLabel) lockLabel.style.display = hasCluster ? '' : 'none';
  ($('pd-merge-section') as HTMLElement).style.display = hasCluster ? '' : 'none';
  ($('pd-more-section') as HTMLElement).style.display = hasCluster ? '' : 'none';
  $('pd-samples-title').textContent = hasCluster ? '头像与样本照片' : '本人照片';

  if (hasCluster) {
    $('pd-stats-text').textContent = `类别：${chip.text} · 累计出现 ${d.hits} 次`;
    $('pd-time-text').textContent = `首次出现：${fmtFull(d.firstSeen)} · 最近出现：${fmtFull(d.lastSeen)}`;
    $('pd-template-text').textContent = `识别模板 ${d.templateCount} 条${d.templateKinds.length ? `（${d.templateKinds.join('、')}）` : ''}；模板库存储特征向量，下方为该人物积累的样本照片`;
  } else {
    $('pd-stats-text').textContent = `本人（模板识别身份） · 关联抓拍 ${d.hits} 次`;
    $('pd-time-text').textContent = d.lastSeen > 0 ? `最近抓拍：${fmtFull(d.lastSeen)}` : '模板身份已注册 · 暂无关联抓拍事件';
    $('pd-template-text').textContent = `识别模板 ${d.templateCount} 条；下方展示本人历史抓拍事件中的照片（从新到旧）`;
  }

  lockEl.checked = Boolean(d.avatarLocked);
  lockEl.disabled = !d.bestFacePath;

  $('pd-sample-count').textContent =
    d.sampleTotal > d.samples.length ? `共 ${d.sampleTotal} 张，最多展示前 500 张（已展示 ${d.samples.length} 张）` : `共 ${d.sampleTotal} 张，展示 ${d.samples.length} 张`;
  $('pd-sample-hint').textContent = hasCluster
    ? '点击缩略图查看大图；「设为头像」会设为当前头像并自动锁定。'
    : '点击缩略图查看大图；照片来自本人事件的抓拍快照。';
  const grid = $('pd-sample-grid');
  if (!d.samples.length) {
    grid.innerHTML = hasCluster
      ? '<div class="empty muted">暂无关联样本照片（可在抓拍后或标记后查看）</div>'
      : '<div class="empty muted">暂无本人抓拍照片（监控识别到本人进入并保存抓拍后会显示在这里）</div>';
  } else {
    grid.innerHTML = d.samples
      .map((s, i) =>
        hasCluster
          ? `<div class="pd-sample-card${s.isBestFace ? ' is-best' : ''}" data-pd-sample-card="1">
          <button class="pd-sample-thumb" type="button" data-action="pd-preview-photo" data-index="${i}" title="点击查看大图">
            <img src="${esc(src(s.facePath))}" alt="样本照片 ${i + 1}" loading="lazy" data-pd-sample-img="1">
            <span class="pd-img-fallback" hidden>文件已不存在</span>
          </button>
          <div class="pd-sample-meta">
            ${s.isBestFace ? '<span class="chip blue">当前头像</span>' : `<span class="muted">${esc(s.source || '样本')}</span>`}
            <span class="muted">质量 ${s.quality.toFixed(2)}</span>
          </div>
          <button class="btn small${s.isBestFace ? '' : ' primary'}" type="button" data-action="pd-set-avatar" data-face-path="${esc(s.facePath)}">设为头像</button>
        </div>`
          : `<div class="pd-sample-card" data-pd-sample-card="1">
          <button class="pd-sample-thumb" type="button" data-action="pd-preview-photo" data-index="${i}" title="点击查看大图">
            <img src="${esc(src(s.facePath))}" alt="本人照片 ${i + 1}" loading="lazy" data-pd-sample-img="1">
            <span class="pd-img-fallback" hidden>文件已不存在</span>
          </button>
          <div class="pd-sample-meta"><span class="muted">${esc(s.source || '本人事件抓拍')}</span></div>
        </div>`,
      )
      .join('');
    grid.querySelectorAll<HTMLImageElement>('img[data-pd-sample-img]').forEach((img) => {
      img.addEventListener('error', () => {
        img.style.display = 'none';
        const fb = img.parentElement?.querySelector<HTMLElement>('.pd-img-fallback');
        if (fb) fb.hidden = false;
      });
    });
  }

  ($('pd-voice-edit-wrap') as HTMLElement).style.display = isSilentKind ? 'none' : '';
  const roEl = $('pd-voice-readonly');
  roEl.hidden = !isSilentKind;
  if (isSilentKind) {
    roEl.innerHTML = `<div class="card muted" style="padding:10px">已忽略/已拉黑人物默认静默处理，可点击「恢复为待辨认」或「修改身份」</div>
      <div class="btn-row pd-btn-row"><button class="btn small" type="button" data-action="restore-person" data-person-id="${d.personId}">恢复为待辨认</button><button class="btn ghost small" type="button" data-action="open-mark" data-person-id="${d.personId}">修改身份</button></div>`;
  } else if (refreshInputs && PD.voiceRule) {
    applyVoiceRuleView(PD.voiceRule, true);
  }

  const mergeOpts = mergeTargetOptions(
    (S.people?.people ?? []).map((p) => ({
      personId: p.person_id,
      clusterId: p.cluster_id,
      rawName: p.name,
      name: p.name || '',
      kindLabel: kindChipInfo(p.kind).text,
      kind: p.kind,
      hits: p.hits,
    })),
    d.personId,
  ).filter((o) => o.clusterId !== d.clusterId);
  const mergeSel = $('pd-merge-target') as HTMLSelectElement;
  const prevVal = mergeSel.value;
  mergeSel.innerHTML = mergeOpts.map((o) => `<option value="${esc(o.key)}">${esc(o.label)}</option>`).join('');
  if (mergeOpts.some((o) => o.key === prevVal)) mergeSel.value = prevVal;
  const mergeSubmit = $('pd-merge-submit') as HTMLButtonElement;
  mergeSubmit.disabled = mergeOpts.length === 0;
  $('pd-merge-hint').textContent = mergeOpts.length
    ? '将当前人物的照片特征与识别模板合并进所选目标，源人物卡片将被移除（仅可选已命名人物）。'
    : '可合并目标需为已命名身份（本人/家人/访客/熟人，且未处于已忽略/已拉黑状态）';

  const p = findPerson(d.personId);
  const more: string[] = [];
  if (d.kind === 'stranger') {
    more.push(`<button class="btn primary small" type="button" data-action="open-mark" data-person-id="${d.personId}">标记/修改身份</button>`);
    more.push(`<button class="btn ghost small" type="button" data-action="ignore-person" data-person-id="${d.personId}">忽略</button>`);
    more.push(`<button class="btn ghost small" type="button" data-action="block-person" data-person-id="${d.personId}">拉黑</button>`);
  } else if (d.kindCategory === 'ignored' || d.kindCategory === 'blocked') {
    more.push(`<button class="btn small" type="button" data-action="restore-person" data-person-id="${d.personId}">恢复为待辨认</button>`);
    more.push(`<button class="btn ghost small" type="button" data-action="open-mark" data-person-id="${d.personId}">修改身份</button>`);
  } else if (d.kind === 'family' || d.kind === 'guest') {
    more.push(`<button class="btn small" type="button" data-action="open-mark" data-person-id="${d.personId}">修改身份</button>`);
  } else {
    more.push(`<button class="btn small" type="button" data-action="open-mark" data-person-id="${d.personId}">增强特征 / 修改身份</button>`);
  }
  if (p?.recent_embedding_id != null) {
    more.push(`<button class="btn ghost small" type="button" data-action="split-person" data-person-id="${d.personId}" data-embedding-id="${p.recent_embedding_id}">拆分最近一次</button>`);
  }
  $('pd-more-actions').innerHTML = more.join('') || '<span class="muted">暂无更多操作</span>';
}

async function openPersonDetail(personId: number, clusterId: number): Promise<void> {
  const seq = ++PD.requestSeq;
  const key = personRequestKey(personId, clusterId);
  PD.currentPersonKey = key;
  PD.detail = null;
  PD.voiceRule = null;
  closePersonPhotoPreview();
  $('person-drawer').hidden = false;
  $('pd-display-name').textContent = '正在加载…';
  $('pd-stats-text').textContent = `人物 #${personId}`;
  $('pd-time-text').textContent = '';
  $('pd-template-text').textContent = '模板库存储特征向量；下方为该人物积累的样本照片';
  $('pd-sample-grid').innerHTML = '<div class="loading-block">正在加载样本…</div>';
  $('pd-sample-count').textContent = '';
  ($('pd-merge-target') as HTMLSelectElement).innerHTML = '';
  $('pd-merge-hint').textContent = '正在加载合并目标…';
  ($('pd-merge-submit') as HTMLButtonElement).disabled = true;
  $('pd-voice-status').textContent = '正在加载语音规则…';

  try {
    const p = findPerson(personId);
    const raw = p?.name?.trim() || '';
    const preKindCat = kindCategoryFor(p?.kind || 'stranger');
    const skipVoicePre = preKindCat === 'ignored' || preKindCat === 'blocked';
    const preSelector: VoiceSelector = raw
      ? { name: raw, kind: preKindCat, clusterId: null }
      : { name: null, kind: preKindCat, clusterId };
    const [d, initialView] = await Promise.all([
      invoke<PersonDetailDto>('get_person_detail', { personId, clusterId }),
      skipVoicePre
        ? Promise.resolve(null)
        : invoke<PersonVoiceRuleView>('get_person_voice_rule', preSelector),
    ]);
    if (seq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return;
    const dSkipVoice = d.kindCategory === 'ignored' || d.kindCategory === 'blocked';
    const selector = personVoiceSelector(d);
    const view: PersonVoiceRuleView | null = dSkipVoice
      ? null
      : (!skipVoicePre && initialView && JSON.stringify(selector) === JSON.stringify(preSelector))
        ? initialView
        : await invoke<PersonVoiceRuleView>('get_person_voice_rule', selector);
    if (seq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return;
    PD.voiceRule = view;
    renderPersonDetail(d, { refreshInputs: true });
  } catch (e) {
    if (seq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return;
    $('pd-display-name').textContent = '人物详情加载失败';
    $('pd-sample-grid').innerHTML = `<div class="error-block">${esc(String(e))}</div>`;
    $('pd-voice-status').textContent = '';
  }
}

async function openOwnerDetail(): Promise<void> {
  const seq = ++PD.requestSeq;
  const key = 'owner:' + personRequestKey(0, 0);
  PD.currentPersonKey = key;
  PD.detail = null;
  PD.voiceRule = null;
  closePersonPhotoPreview();
  $('person-drawer').hidden = false;
  $('pd-display-name').textContent = '正在加载…';
  $('pd-stats-text').textContent = '本人（模板识别身份）';
  $('pd-time-text').textContent = '';
  $('pd-template-text').textContent = '正在加载识别模板与本人照片…';
  $('pd-sample-grid').innerHTML = '<div class="loading-block">正在加载样本…</div>';
  $('pd-sample-count').textContent = '';
  ($('pd-merge-target') as HTMLSelectElement).innerHTML = '';
  $('pd-merge-hint').textContent = '';
  ($('pd-merge-submit') as HTMLButtonElement).disabled = true;
  $('pd-voice-status').textContent = '正在加载语音规则…';

  try {
    const preSelector: VoiceSelector = {
      name: (S.people?.owner?.name || '').trim() || '本人',
      kind: 'owner',
      clusterId: null,
    };
    const [d, initialView] = await Promise.all([
      invoke<PersonDetailDto>('get_owner_detail', {}),
      invoke<PersonVoiceRuleView>('get_person_voice_rule', preSelector),
    ]);
    if (seq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return;
    const selector = personVoiceSelector(d);
    const view =
      JSON.stringify(selector) === JSON.stringify(preSelector)
        ? initialView
        : await invoke<PersonVoiceRuleView>('get_person_voice_rule', selector);
    if (seq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return;
    PD.voiceRule = view;
    renderPersonDetail(d, { refreshInputs: true });
  } catch (e) {
    if (seq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return;
    $('pd-display-name').textContent = '本人详情加载失败';
    $('pd-sample-grid').innerHTML = `<div class="error-block">${esc(String(e))}</div>`;
    $('pd-voice-status').textContent = '';
  }
}

function renderDetailAfterAvatarRefresh(d: PersonDetailDto): void {
  renderPersonDetail(d, { refreshInputs: false });
}

async function applyAvatarChange(facePath: string, lock: boolean, okMsg: string): Promise<boolean> {
  const d = PD.detail;
  const key = PD.currentPersonKey;
  const seq = PD.requestSeq;
  if (!d || !key || !facePath) return false;
  try {
    const next = await invoke<PersonDetailDto>('set_person_avatar', {
      personId: d.personId,
      clusterId: d.clusterId,
      facePath,
      lock,
    });
    if (seq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return false;
    renderDetailAfterAvatarRefresh(next);
    toast(okMsg);
    await refreshPeopleRelated();
    return true;
  } catch (e) {
    toast(`设置头像失败：${String(e)}`);
    return false;
  }
}

async function onAvatarLockChange(cb: HTMLInputElement): Promise<void> {
  const d = PD.detail;
  if (!d || !d.bestFacePath) return;
  const prevLocked = Boolean(d.avatarLocked);
  const desired = cb.checked;
  cb.disabled = true;
  try {
    const ok = await applyAvatarChange(d.bestFacePath, desired, desired ? '已锁定当前头像' : '已解除头像锁定');
    if (!ok) cb.checked = prevLocked;
  } finally {
    cb.disabled = !PD.detail?.bestFacePath;
  }
}

async function refreshDetailAfterRename(
  personId: number,
  clusterId: number,
  newName: string,
  expectedSeq: number = PD.requestSeq,
): Promise<boolean> {
  const key = personRequestKey(personId, clusterId);
  if (expectedSeq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return false;
  const raw = newName.trim();
  const cur = PD.detail;
  const kind = cur?.kind || 'stranger';
  const selector: VoiceSelector = raw
    ? { name: raw, kind: kindCategoryFor(kind), clusterId: null }
    : { name: null, kind: kindCategoryFor(kind), clusterId };
  const [nextDetail, nextView] = await Promise.all([
    invoke<PersonDetailDto>('get_person_detail', { personId, clusterId }),
    invoke<PersonVoiceRuleView>('get_person_voice_rule', selector),
  ]);
  if (expectedSeq !== PD.requestSeq || PD.currentPersonKey !== key || $('person-drawer').hidden) return false;
  const syncedName = newName.trim() || nextDetail.rawName || '';
  const mergedDetail: PersonDetailDto = {
    ...nextDetail,
    name: syncedName || nextDetail.name,
    rawName: syncedName || nextDetail.rawName,
  };
  PD.voiceRule = nextView;
  renderPersonDetail(mergedDetail, { refreshInputs: false });
  ($('pd-name-input') as HTMLInputElement).value = syncedName;
  applyVoiceRuleLabels(nextView);
  return true;
}

async function savePersonName(): Promise<void> {
  const d = PD.detail;
  const key = PD.currentPersonKey;
  const seq = PD.requestSeq;
  if (!d || !key) return;
  const newName = ($('pd-name-input') as HTMLInputElement).value.trim();
  if (d.kindCategory === 'stranger' && !(d.rawName || '').trim()) {
    if (!newName) {
      toast('请先输入称呼');
      return;
    }
    const p = findPerson(d.personId);
    if (p) {
      closePersonDetail();
      openMarkModal(p, newName);
      return;
    }
    toast('请先输入称呼后再标记身份');
    return;
  }
  if (!newName) {
    toast('请填写称呼');
    return;
  }
  const btn = $('pd-name-save') as HTMLButtonElement;
  btn.disabled = true;
  try {
    const res = await invoke<{ name: string }>('rename_person', { personId: d.personId, newName });
    toast(`已保存名称「${res.name}」`);
    await refreshPeopleRelated();
    if (seq === PD.requestSeq && PD.currentPersonKey === key && !$('person-drawer').hidden) {
      await refreshDetailAfterRename(d.personId, d.clusterId, res.name || newName, seq);
    }
  } catch (e) {
    toast(`保存名称失败：${String(e)}`);
  } finally {
    btn.disabled = false;
  }
}

async function savePersonVoice(remove: boolean): Promise<void> {
  const d = PD.detail;
  const key = PD.currentPersonKey;
  if (!d || !key) return;
  const cooldownSeconds = readVoiceFormCooldown();
  if (cooldownSeconds === undefined) {
    toast('冷却秒数需为 0–3600 的整数');
    return;
  }
  const text = remove ? '' : ($('pd-voice-text') as HTMLTextAreaElement).value;
  const enabled = ($('pd-voice-enabled') as HTMLInputElement).checked;
  const sel = personVoiceSelector(d);
  try {
    const view = await invoke<PersonVoiceRuleView>('save_person_voice_rule', {
      name: sel.name,
      kind: sel.kind,
      clusterId: sel.clusterId,
      text,
      cooldownSeconds,
      enabled,
      remove,
    });
    if (PD.currentPersonKey !== key) return;
    PD.voiceRule = view;
    applyVoiceRuleView(view, true);
    toast(remove ? '已恢复默认文案' : '已保存，监控将在几秒内自动生效（无需重启）');
  } catch (e) {
    toast(`${remove ? '恢复默认' : '保存'}失败：${String(e)}`);
  }
}

async function previewPersonVoice(): Promise<void> {
  const d = PD.detail;
  if (!d) return;
  const btn = $('pd-voice-preview') as HTMLButtonElement;
  const inputText = ($('pd-voice-text') as HTMLTextAreaElement).value.trim();
  const baseText = inputText || PD.voiceRule?.effectiveText || PD.voiceRule?.defaultText || '';
  const text = renderPreviewText(baseText, {
    name: d.rawName,
    kindLabel: voiceKindLabel(d),
    kindCategory: d.kindCategory,
    hits: d.hits,
  });
  if (!text) {
    toast('没有可试听的文案');
    return;
  }
  btn.disabled = true;
  btn.textContent = '播报中…';
  try {
    const msg = await invoke<string>('preview_voice', { text });
    toast(msg || `试听播放完成：${text}`);
  } catch (e) {
    toast(`试听失败：${String(e)}`);
  } finally {
    btn.disabled = false;
    btn.textContent = '试听';
  }
}

async function mergeCurrentPerson(): Promise<void> {
  const d = PD.detail;
  if (!d) return;
  const targetKey = ($('pd-merge-target') as HTMLSelectElement).value;
  const [tpStr, tcStr] = targetKey.split(':');
  const targetPersonId = Number(tpStr);
  const targetClusterId = Number(tcStr);
  if (!targetPersonId || !targetClusterId) {
    toast('请选择要合并到的已命名目标人物');
    return;
  }
  const targetOpt = mergeTargetOptions(
    (S.people?.people ?? []).map((p) => ({
      personId: p.person_id, clusterId: p.cluster_id, rawName: p.name, name: p.name || '',
      kindLabel: kindChipInfo(p.kind).text, kind: p.kind, hits: p.hits,
    })),
    d.personId,
  ).find((o) => o.key === targetKey);
  const ok = await askConfirm(
    '合并人物',
    `将把「${d.name}」的照片特征与识别模板合并进「${targetOpt?.label || targetKey}」，源人物卡片将被移除，历史事件归入目标人物。此操作不可一键撤销，确定继续吗？`,
    '确认合并',
  );
  if (!ok) return;
  const expectedKey = personRequestKey(d.personId, d.clusterId);
  try {
    const res = await invoke<{ movedEmbeddings: number; mergedTemplates: number }>('merge_person', {
      sourcePersonId: d.personId,
      sourceClusterId: d.clusterId,
      targetPersonId,
      targetClusterId,
    });
    toast(`已合并人物：迁移 ${res.movedEmbeddings} 条特征、${res.mergedTemplates} 条模板`);
    if (shouldCloseDrawerAfterAction(PD.currentPersonKey, expectedKey, $('person-drawer').hidden === true)) {
      closePersonDetail();
    }
    await refreshPeopleRelated();
    renderOverview();
  } catch (e) {
    toast(`合并失败：${String(e)}`);
  }
}

function openPersonPhotoPreview(index: number): void {
  if (!PD.detail || !PD.detail.samples[index]) return;
  PD.previewIndex = index;
  renderPersonPhotoPreview();
  $('person-photo-preview').hidden = false;
}

function renderPersonPhotoPreview(): void {
  const d = PD.detail;
  if (!d || !d.samples.length) {
    closePersonPhotoPreview();
    return;
  }
  const len = d.samples.length;
  PD.previewIndex = ((PD.previewIndex % len) + len) % len;
  const s = d.samples[PD.previewIndex];
  $('ppv-title').textContent = `样本照片 · ${fmtFull(s.createdAt)}`;
  $('ppv-counter').textContent = `${PD.previewIndex + 1} / ${len}`;
  const stage = $('ppv-stage');
  stage.innerHTML = `<img src="${esc(src(s.facePath))}" alt="样本大图">`;
  const img = stage.querySelector('img');
  img?.addEventListener('error', () => {
    img.replaceWith(fallbackDiv('图片无法加载，文件可能已被清理或不存在。'));
  });
  ($('ppv-prev') as HTMLButtonElement).disabled = len < 2;
  ($('ppv-next') as HTMLButtonElement).disabled = len < 2;
  $('ppv-event').hidden = s.eventId == null;
}

function stepPersonPhotoPreview(delta: number): void {
  if (!PD.detail || PD.detail.samples.length < 2) return;
  PD.previewIndex += delta;
  renderPersonPhotoPreview();
}

async function openEventFromPhotoPreview(): Promise<void> {
  const sample = PD.detail?.samples[PD.previewIndex];
  if (!sample || sample.eventId == null) return;
  const eventId = sample.eventId;
  // T9：按精确 id 直查事件；查询成功前不关抽屉、不切页，失败给出明确错误并保留抽屉
  let row: EventRow | undefined;
  try {
    row = (await invoke<EventRow | null>('get_event_by_id', { id: eventId })) ?? undefined;
  } catch (e) {
    toast(`查询事件失败：${String(e)}`);
    return;
  }
  if (!row) {
    toast('未找到对应事件，可能已被清理');
    return;
  }
  closePersonPhotoPreview();
  closePersonDetail();
  if (row.snapshot_path || row.video_path || sample.facePath) {
    openMedia({
      jpg: row.snapshot_path || sample.facePath || '',
      mp4: row.video_path || '',
      title: eventTitle(row),
      sub: `${fmtFull(row.ts_ms)} · ${eventSub(row)}`,
      eventId: row.id,
    });
  } else {
    toast('该事件没有抓拍图片或录像');
  }
}

async function runPersonDrawerSelftest(out: Record<string, boolean>, errors: string[]): Promise<void> {
  out.person_detail_ipc_ok = false;
  out.person_voice_rule_ipc_roundtrip_ok = false;
  out.person_card_click_drawer_ok = false;
  out.person_drawer_render_ok = false;
  out.person_drawer_draft_preserved_ok = false;
  out.person_drawer_ignored_blocked_ok = false;
  const origView = S.view;
  const origFilter = S.peopleFilter;
  try {
    const peoplePayload = S.people ?? (await invoke<PeoplePayload>('list_people'));
    S.people = peoplePayload;
    const first = (peoplePayload.people || [])[0];
    if (!first) {
      errors.push('B2 自检：人物列表为空，无法测试详情抽屉');
      return;
    }

    try {
      const d = await invoke<PersonDetailDto>('get_person_detail', { personId: first.person_id, clusterId: first.cluster_id });
      out.person_detail_ipc_ok =
        d.personId === first.person_id &&
        d.clusterId === first.cluster_id &&
        Array.isArray(d.samples) &&
        typeof d.templateCount === 'number' &&
        typeof d.avatarLocked === 'boolean';
    } catch (e) {
      errors.push(`B2 详情 IPC 自检异常：${String(e)}`);
    }

    try {
      const d = await invoke<PersonDetailDto>('get_person_detail', { personId: first.person_id, clusterId: first.cluster_id });
      const sel = personVoiceSelector(d);
      const original = await invoke<PersonVoiceRuleView>('get_person_voice_rule', sel);
      let roundtripOk = false;
      try {
        await invoke<PersonVoiceRuleView>('save_person_voice_rule', {
          name: sel.name, kind: sel.kind, clusterId: sel.clusterId,
          text: '自检专属 {name}', cooldownSeconds: null, enabled: true, remove: false,
        });
        const v1 = await invoke<PersonVoiceRuleView>('get_person_voice_rule', sel);
        await invoke<PersonVoiceRuleView>('save_person_voice_rule', {
          name: sel.name, kind: sel.kind, clusterId: sel.clusterId,
          text: '', cooldownSeconds: null, enabled: true, remove: true,
        });
        const v2 = await invoke<PersonVoiceRuleView>('get_person_voice_rule', sel);
        roundtripOk = v1.isOverride === true && v1.text === '自检专属 {name}' && v2.isOverride === false;
      } finally {
        if (original.isOverride) {
          await invoke<PersonVoiceRuleView>('save_person_voice_rule', {
            name: sel.name, kind: sel.kind, clusterId: sel.clusterId,
            text: original.text, cooldownSeconds: original.cooldownSeconds, enabled: original.enabled, remove: false,
          });
        }
      }
      out.person_voice_rule_ipc_roundtrip_ok = roundtripOk;
    } catch (e) {
      errors.push(`B2 语音规则 IPC 自检异常：${String(e)}`);
    }

    // DOM 抽屉测试：切到 people 页派发真实卡片非按钮子元素 click，完成后恢复原视图与筛选。
    try {
      S.peopleFilter = 'all';
      switchView('people');
      renderPeople();
      await nextFrame();
      const card = document.querySelector<HTMLElement>('[data-person-card]');
      if (!card) {
        errors.push('B2 抽屉 DOM 自检：未找到人物卡片');
        return;
      }
      const pid = Number(card.dataset.personId || '0');
      const cid = Number(card.dataset.clusterId || '0');
      const expected = await invoke<PersonDetailDto>('get_person_detail', { personId: pid, clusterId: cid });
      const clickTarget =
        card.querySelector<HTMLElement>('.person-head .name') ||
        card.querySelector<HTMLElement>('.avatar') ||
        card;
      clickTarget.dispatchEvent(new MouseEvent('click', { bubbles: true }));

      const start = Date.now();
      let opened = false;
      while (Date.now() - start < 4000) {
        opened = Boolean(
          !$('person-drawer').hidden &&
            PD.detail &&
            PD.detail.personId === expected.personId &&
            PD.detail.clusterId === expected.clusterId &&
            $('pd-sample-grid').querySelectorAll('.pd-sample-card').length === expected.samples.length,
        );
        if (opened) break;
        await new Promise((r) => window.setTimeout(r, 100));
      }
      const nameShown = ($('pd-display-name').textContent || '').includes(expected.name);
      const renderedCount = $('pd-sample-grid').querySelectorAll('.pd-sample-card').length;
      const voiceIdsOk =
        Boolean(document.getElementById('pd-voice-text')) &&
        Boolean(document.getElementById('pd-voice-cooldown')) &&
        Boolean(document.getElementById('pd-voice-enabled')) &&
        Boolean(document.getElementById('pd-voice-preview'));
      const hintHasVars = ($('pd-voice-section').textContent || '').includes('{name}');
      out.person_drawer_render_ok = opened && renderedCount === expected.samples.length && voiceIdsOk && hintHasVars;

      if (opened && PD.detail) {
        const detailBefore = PD.detail;
        const textEl = $('pd-voice-text') as HTMLTextAreaElement;
        const cdEl = $('pd-voice-cooldown') as HTMLInputElement;
        const enEl = $('pd-voice-enabled') as HTMLInputElement;
        const nameEl = $('pd-name-input') as HTMLInputElement;
        const lockEl = $('pd-avatar-lock') as HTMLInputElement;
        const savedInputs = { text: textEl.value, cd: cdEl.value, en: enEl.checked, name: nameEl.value };
        const sentinel = '未保存草稿自检哨兵';
        try {
          textEl.value = sentinel;
          cdEl.value = '123';
          enEl.checked = !savedInputs.en;
          nameEl.value = '姓名草稿哨兵';
          // T9：真实 set_person_avatar IPC（fixture 副本）往返后还原，后端坏了这项必须红
          const targetSample = detailBefore.samples.find((s) => !s.isBestFace) || detailBefore.samples[0];
          let avatarDetail: PersonDetailDto | null = null;
          try {
            if (!targetSample) throw new Error('无样本可设头像（fixture 需含样本照片）');
            // safe_media 返回绝对路径；IPC 按库内存储路径（root 相对）匹配样本，需转回相对
            const rootPrefix = ((S.settings?.root || '').replace(/\/+$/, '') + '/').toLowerCase();
            const toRootRelative = (q: string): string => {
              const norm = q.replace(/\\/g, '/');
              return norm.toLowerCase().startsWith(rootPrefix) ? norm.slice(rootPrefix.length) : norm;
            };
            avatarDetail = await invoke<PersonDetailDto>('set_person_avatar', {
              personId: detailBefore.personId,
              clusterId: detailBefore.clusterId,
              facePath: toRootRelative(targetSample.facePath),
              lock: true,
            });
            renderDetailAfterAvatarRefresh(avatarDetail);
            const origBest = detailBefore.samples.find((s) => s.isBestFace) || detailBefore.samples[0];
            if (origBest) {
              await invoke<PersonDetailDto>('set_person_avatar', {
                personId: detailBefore.personId,
                clusterId: detailBefore.clusterId,
                facePath: toRootRelative(origBest.facePath),
                lock: detailBefore.avatarLocked,
              });
            }
          } catch (e) {
            errors.push(`B2 真实设头像 IPC 自检异常：${String(e)}`);
          }
          const lockUpdated = lockEl.checked === Boolean(avatarDetail ? avatarDetail.avatarLocked : detailBefore.avatarLocked);
          const badgeCount = Array.from($('pd-sample-grid').querySelectorAll('.pd-sample-card .chip')).filter((el) => el.textContent === '当前头像').length;
          const badgesUpdated = badgeCount === (avatarDetail ? avatarDetail.samples.filter((s) => s.isBestFace).length : detailBefore.samples.filter((s) => s.isBestFace).length);
          const avatarDraftOk =
            textEl.value === sentinel &&
            cdEl.value === '123' &&
            enEl.checked === !savedInputs.en &&
            nameEl.value === '姓名草稿哨兵' &&
            avatarDetail != null &&
            lockUpdated &&
            badgesUpdated;

          // T9：真实 rename_person IPC（fixture 副本）往返再还原，并断言模板/名字一致性（T5 模板归属）
          textEl.value = sentinel;
          nameEl.value = '改名前草稿';
          const renameName = '自检改名哨兵名';
          let renameIpcOk = false;
          let templateConsistent = false;
          let renameRestored = false;
          if (!detailBefore.rawName || !detailBefore.rawName.trim()) {
            errors.push('B2 真实改名自检：people[0] 无名字，fixture 不符合预期');
          } else {
            try {
              const tplBefore = PD.detail?.templateCount ?? 0;
              const rn = await invoke<{ updatedTemplates: number; updatedEvents: number }>('rename_person', {
                personId: detailBefore.personId,
                newName: renameName,
              });
              const refreshed = await refreshDetailAfterRename(detailBefore.personId, detailBefore.clusterId, renameName, PD.requestSeq);
              renameIpcOk = refreshed && PD.detail?.rawName === renameName;
              templateConsistent = (PD.detail?.templateCount ?? -1) === tplBefore && rn.updatedTemplates === tplBefore;
              const back = await invoke<{ updatedTemplates: number }>('rename_person', {
                personId: detailBefore.personId,
                newName: detailBefore.rawName,
              });
              const reDetail = await invoke<PersonDetailDto>('get_person_detail', { personId: detailBefore.personId, clusterId: detailBefore.clusterId });
              renameRestored = reDetail.rawName === detailBefore.rawName && back.updatedTemplates === rn.updatedTemplates;
            } catch (e) {
              errors.push(`B2 真实改名 IPC 自检异常：${String(e)}`);
            }
          }
          const renameDraftOk =
            renameIpcOk &&
            templateConsistent &&
            renameRestored &&
            textEl.value === sentinel &&
            cdEl.value === '123' &&
            enEl.checked === !savedInputs.en &&
            nameEl.value === renameName &&
            PD.detail?.rawName === renameName &&
            textEl.placeholder === PD.voiceRule?.defaultText;
          out.person_drawer_draft_preserved_ok = avatarDraftOk && renameDraftOk;
        } finally {
          renderDetailAfterAvatarRefresh(detailBefore);
          textEl.value = savedInputs.text;
          cdEl.value = savedInputs.cd;
          enEl.checked = savedInputs.en;
          nameEl.value = savedInputs.name;
        }
      }
      if (!out.person_drawer_draft_preserved_ok) errors.push('B2 抽屉头像刷新或改名后刷新保留未保存草稿自检未通过');

      // T9：ignored/blocked 人物抽屉打开与关键信息断言（此前自检只挑 people[0]＝本人）
      try {
        let ibOk = true;
        for (const want of [
          { kind: 'ignored', chip: '已忽略' },
          { kind: 'blocked', chip: '已拉黑' },
        ] as const) {
          const cardEl = document.querySelector<HTMLElement>(`[data-person-card][data-kind="${want.kind}"]`);
          if (!cardEl) {
            ibOk = false;
            errors.push(`B2 自检：缺少 ${want.kind} 人物卡片（fixture 需含 ${want.kind} 人物）`);
            continue;
          }
          const pid2 = Number(cardEl.dataset.personId || '0');
          const cid2 = Number(cardEl.dataset.clusterId || '0');
          const expDetail = await invoke<PersonDetailDto>('get_person_detail', { personId: pid2, clusterId: cid2 });
          cardEl.dispatchEvent(new MouseEvent('click', { bubbles: true }));
          const start2 = Date.now();
          let opened2 = false;
          while (Date.now() - start2 < 4000) {
            opened2 = Boolean(!$('person-drawer').hidden && PD.detail && PD.detail.personId === pid2 && PD.detail.clusterId === cid2);
            if (opened2) break;
            await new Promise((r) => window.setTimeout(r, 100));
          }
          const drawerText = $('person-drawer').textContent || '';
          const chipOk = drawerText.includes(want.chip);
          const kindOk = PD.detail?.kind === want.kind && expDetail.kind === want.kind;
          if (!(opened2 && chipOk && kindOk)) {
            ibOk = false;
            errors.push(`B2 自检：${want.kind} 抽屉断言未通过（opened=${opened2} chip=${chipOk} kind=${kindOk}）`);
          }
          closePersonDetail();
          await new Promise((r) => window.setTimeout(r, 50));
        }
        out.person_drawer_ignored_blocked_ok = ibOk;
      } catch (e) {
        out.person_drawer_ignored_blocked_ok = false;
        errors.push(`B2 ignored/blocked 抽屉自检异常：${String(e)}`);
      }
      if (!out.person_drawer_ignored_blocked_ok) errors.push('B2 自检未通过：person_drawer_ignored_blocked_ok');

      closePersonDetail();
      const closed = $('person-drawer').hidden === true;
      out.person_card_click_drawer_ok = opened && nameShown && closed;
      if (!out.person_card_click_drawer_ok) errors.push('B2 卡片点击打开/关闭抽屉自检未通过');
      if (!out.person_drawer_render_ok) errors.push('B2 抽屉样本/语音区渲染自检未通过');
    } catch (e) {
      errors.push(`B2 抽屉 DOM 自检异常：${String(e)}`);
    }
    for (const k of ['person_detail_ipc_ok', 'person_voice_rule_ipc_roundtrip_ok']) {
      if (!out[k]) errors.push(`B2 自检未通过：${k}`);
    }
  } catch (e) {
    errors.push(`B2 自检协调异常：${String(e)}`);
  } finally {
    closePersonDetail();
    S.peopleFilter = origFilter;
    switchView(origView);
    renderPeople();
  }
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
  if (!$('person-drawer').hidden) closePersonDetail();
  if (S.view === 'events' && view !== 'events') {
    S.eventSelectMode = false;
    S.selectedEventIds.clear();
  }
  S.view = view;
  if (view === 'overview' || view === 'settings') void loadStorageStats();
  if (view === 'events' && S.loaded) void refreshEventsList();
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
    syncUpdateBadge();
  }
}

// ---------------------------------------------------------------- data loading

async function refreshEventsList(): Promise<void> {
  // T9：允许带新条件重新发起；旧在途响应按请求序号丢弃，不再覆盖新条件结果
  const seq = ++S.eventsReqSeq;
  const limit = Math.min(PAGE, EVENTS_HARD_CAP);
  S.eventsLoading = true;
  renderEvents();
  try {
    const rows = await invoke<EventRow[]>('list_events', { limit, offset: 0, filter: buildBackendEventFilter(S.eventFilter) });
    if (!shouldApplyEventsResponse(seq, S.eventsReqSeq)) return;
    S.events = rows;
    S.selectedEventIds = intersectSelected(S.selectedEventIds, rows.map((e) => e.id));
    S.eventsDone = rows.length < limit;
    S.eventsErr = '';
  } catch (e) {
    if (!shouldApplyEventsResponse(seq, S.eventsReqSeq)) return;
    S.eventsErr = String(e);
  } finally {
    if (shouldApplyEventsResponse(seq, S.eventsReqSeq)) {
      S.eventsLoading = false;
      renderEvents();
      renderOverview();
      hookImgFallbacks($('view-overview'));
    }
  }
}

async function loadMoreEvents(): Promise<void> {
  if (S.eventsLoading || S.eventsDone) return;
  const seq = ++S.eventsReqSeq;
  // T9：limit 受 1000 硬顶约束；eventsDone 判定基于本次请求 limit，避免 1000 顶时误报「已加载全部」
  const limit = Math.min(S.events.length + PAGE, EVENTS_HARD_CAP);
  S.eventsLoading = true;
  renderEvents();
  try {
    const rows = await invoke<EventRow[]>('list_events', { limit, offset: 0, filter: buildBackendEventFilter(S.eventFilter) });
    if (!shouldApplyEventsResponse(seq, S.eventsReqSeq)) return;
    S.events = rows;
    S.selectedEventIds = intersectSelected(S.selectedEventIds, rows.map((e) => e.id));
    S.eventsDone = rows.length < limit;
    S.eventsErr = '';
  } catch (e) {
    if (!shouldApplyEventsResponse(seq, S.eventsReqSeq)) return;
    S.eventsErr = String(e);
  } finally {
    if (shouldApplyEventsResponse(seq, S.eventsReqSeq)) {
      S.eventsLoading = false;
      renderEvents();
    }
  }
}

async function refreshData(): Promise<void> {
  const seq = ++S.eventsReqSeq;
  const evLimit = Math.min(Math.max(PAGE, S.events.length), EVENTS_HARD_CAP);
  const [stR, evR, capR, visR, pplR, recR] = await Promise.allSettled([
    invoke<StatusPayload>('get_status'),
    invoke<EventRow[]>('list_events', { limit: evLimit, offset: 0, filter: buildBackendEventFilter(S.eventFilter) }),
    invoke<CaptureDay[]>('list_captures', { limit: CAPTURE_LIMIT }),
    invoke<VisionSummary>('get_vision_summary'),
    invoke<PeoplePayload>('list_people'),
    invoke<EventRow[]>('list_events', { limit: 20, offset: 0 }),
  ]);
  if (stR.status === 'fulfilled') {
    S.status = stR.value;
    S.statusErr = stR.value.error || '';
  } else {
    S.statusErr = String(stR.reason);
  }
  if (evR.status === 'fulfilled') {
    if (shouldApplyEventsResponse(seq, S.eventsReqSeq)) {
      S.events = evR.value;
      S.selectedEventIds = intersectSelected(S.selectedEventIds, evR.value.map((e) => e.id));
      S.eventsDone = evR.value.length < evLimit;
      S.eventsErr = '';
    }
  } else if (shouldApplyEventsResponse(seq, S.eventsReqSeq)) {
    S.eventsErr = String(evR.reason);
  }
  if (recR.status === 'fulfilled') {
    S.recentEvents = recR.value;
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

function runSidebarSelftest(out: Record<string, boolean>, errors: string[]): void {
  const aside = document.querySelector<HTMLElement>('.sidebar');
  const btn = document.getElementById('sidebar-toggle') as HTMLButtonElement | null;
  const dot = document.getElementById('nav-settings-dot') as HTMLElement | null;
  let storedOrig: string | null = null;
  try {
    storedOrig = localStorage.getItem(SIDEBAR_COLLAPSED_KEY);
  } catch {
    storedOrig = null;
  }
  const collapsedOrig = sidebarCollapsed;

  const stateConsistent = (expected: boolean): boolean => {
    let ls: string | null = null;
    try {
      ls = localStorage.getItem(SIDEBAR_COLLAPSED_KEY);
    } catch {
      ls = null;
    }
    return (
      !!aside &&
      aside.classList.contains('sidebar-collapsed') === expected &&
      sidebarCollapsed === expected &&
      btn?.getAttribute('aria-expanded') === (expected ? 'false' : 'true') &&
      ls === (expected ? '1' : '0')
    );
  };

  try {
    btn?.click();
    const step1 = stateConsistent(!collapsedOrig);
    btn?.click();
    const step2 = stateConsistent(collapsedOrig);
    out.sidebar_collapse_toggle_ok = !!(btn && step1 && step2);
    if (!out.sidebar_collapse_toggle_ok) errors.push('侧栏：折叠切换两次后状态/class/aria-expanded/localStorage 未同步');

    const prevTransition = aside ? aside.style.transition : '';
    let overflowOk = false;
    try {
      if (aside) aside.style.transition = 'none';
      applySidebarCollapsed(true, false);
      if (aside) void aside.offsetWidth; // 强制 layout，避免读到 0.2s 宽度过渡起始值
      overflowOk = !!aside && aside.scrollWidth <= aside.clientWidth + 1;
    } finally {
      if (aside) {
        aside.style.transition = prevTransition;
        void aside.offsetWidth;
      }
    }
    out.sidebar_collapsed_no_overflow = overflowOk;
    if (!out.sidebar_collapsed_no_overflow) errors.push('侧栏：折叠态出现横向溢出');

    const dotHiddenOrig = dot ? dot.hidden : true;
    if (dot) dot.hidden = false;
    out.nav_dot_not_hidden_by_collapsed_rule = !!dot && getComputedStyle(dot).display !== 'none';
    if (dot) dot.hidden = dotHiddenOrig;
    if (!out.nav_dot_not_hidden_by_collapsed_rule) errors.push('侧栏：折叠态下 .nav-dot 被隐藏规则误伤');
  } catch (e) {
    out.sidebar_collapse_toggle_ok = false;
    out.sidebar_collapsed_no_overflow = false;
    out.nav_dot_not_hidden_by_collapsed_rule = false;
    errors.push(`侧栏自检异常：${String(e)}`);
  } finally {
    applySidebarCollapsed(collapsedOrig, false);
    try {
      if (storedOrig === null) localStorage.removeItem(SIDEBAR_COLLAPSED_KEY);
      else localStorage.setItem(SIDEBAR_COLLAPSED_KEY, storedOrig);
    } catch {
      /* ignore */
    }
  }

  try {
    const m = updateBadgeModel({ currentVersion: '0.2.7', hasUpdate: true, latestVersion: '0.2.8', collapsed: false });
    const tmp = document.createElement('button');
    applyBadgeModelTo(tmp, m);
    const ok1 = m.showBadge && m.badgeText === '新版 0.2.8' && !tmp.hidden && tmp.textContent === '新版 0.2.8';
    applyBadgeModelTo(tmp, updateBadgeModel({ currentVersion: '0.2.7', hasUpdate: false }));
    out.sidebar_update_badge_render_ok = Boolean(ok1 && tmp.hidden);
    if (!out.sidebar_update_badge_render_ok) errors.push('侧栏：更新胶囊模型或 DOM 渲染不符合预期');
  } catch (e) {
    out.sidebar_update_badge_render_ok = false;
    errors.push(`侧栏胶囊自检异常：${String(e)}`);
  }

  const cm = document.getElementById('confirm-modal');
  const um = document.getElementById('update-modal');
  const cmHidden = cm ? cm.hidden : true;
  const umHidden = um ? um.hidden : true;
  try {
    if (cm) cm.hidden = false;
    if (um) um.hidden = false;
    const cmZ = cm ? Number.parseInt(getComputedStyle(cm).zIndex, 10) : NaN;
    const umZ = um ? Number.parseInt(getComputedStyle(um).zIndex, 10) : NaN;
    out.update_modal_layering_ok = Number.isFinite(cmZ) && Number.isFinite(umZ) && cmZ > umZ && cmZ > 40;
    if (!out.update_modal_layering_ok) errors.push('弹窗层级：#confirm-modal 未高于 #update-modal 或预留抽屉层 40');
  } catch (e) {
    out.update_modal_layering_ok = false;
    errors.push(`弹窗层级自检异常：${String(e)}`);
  } finally {
    if (cm) cm.hidden = cmHidden;
    if (um) um.hidden = umHidden;
  }
}

async function sendReady(ok: boolean): Promise<void> {
  const b1Checks: Record<string, boolean> = {};
  if (S.selftest) runSidebarSelftest(b1Checks, S.initErrors);
  const b2Checks: Record<string, boolean> = {};
  if (S.selftest) await runPersonDrawerSelftest(b2Checks, S.initErrors);
  const b3Checks: Record<string, boolean> = {};
  if (S.selftest) await runB3Selftest(b3Checks, S.initErrors);
  const finalOk = ok && S.initErrors.length === 0;
  const payload = {
    ok: finalOk,
    title: document.title,
    page: S.view,
    env_warnings: S.envWarnings,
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
      ...b1Checks,
      ...b2Checks,
      ...b3Checks,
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
    S.recentEvents = evR.value.slice(0, 20);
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
    if (!autoR.value.ok) S.envWarnings.push(`autostart_status 环境告警：${autoR.value.error || autoR.value.message || '未知原因'}`);
  } else {
    S.autostart = { ok: false, enabled: false, message: '读取开机自启失败', error: String(autoR.reason) };
    S.envWarnings.push(`autostart_status 环境告警：${String(autoR.reason)}`);
  }
  await loadStorageStats();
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
    if (!updateAutoTimer) {
      updateAutoTimer = window.setInterval(() => {
        void doCheckUpdate(false);
      }, 6 * 60 * 60 * 1000);
    }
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
    if (target.id === 'update-modal') {
      closeUpdateModal();
      return;
    }
    if (target.id === 'person-drawer-backdrop') {
      closePersonDetail();
      return;
    }
    if (target.id === 'person-photo-preview') {
      closePersonPhotoPreview();
      return;
    }
    const nav = target.closest<HTMLElement>('[data-view]');
    if (nav && nav.dataset.view) {
      switchView(nav.dataset.view as ViewName);
      return;
    }
    const actEl = target.closest<HTMLElement>('[data-action]');
    if (!actEl) {
      const card = target.closest<HTMLElement>('[data-person-card]');
      if (card && shouldOpenPersonDetail(target)) {
        const pid = Number(card.dataset.personId || '0');
        const cid = Number(card.dataset.clusterId || '0');
        if (pid > 0 && cid > 0) void openPersonDetail(pid, cid);
      } else if (target.closest('[data-owner-card]') && shouldOpenPersonDetail(target)) {
        void openOwnerDetail();
      }
      return;
    }
    const action = actEl.dataset.action || '';
    if (
      actEl.closest('#person-drawer') &&
      (action === 'open-mark' || action === 'ignore-person' || action === 'block-person' || action === 'restore-person')
    ) {
      closePersonDetail();
    }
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
    } else if (action === 'open-owner-detail') {
      void openOwnerDetail();
    } else if (action === 'close-person-drawer') {
      closePersonDetail();
    } else if (action === 'close-person-preview') {
      closePersonPhotoPreview();
    } else if (action === 'pd-preview-photo') {
      openPersonPhotoPreview(Number(actEl.dataset.index || '0'));
    } else if (action === 'pd-set-avatar') {
      void applyAvatarChange(actEl.dataset.facePath || '', true, '已设为头像并锁定');
    } else if (action === 'pd-save-name') {
      void savePersonName();
    } else if (action === 'pd-voice-save') {
      void savePersonVoice(false);
    } else if (action === 'pd-voice-reset') {
      void savePersonVoice(true);
    } else if (action === 'pd-voice-preview') {
      void previewPersonVoice();
    } else if (action === 'pd-merge-submit') {
      void mergeCurrentPerson();
    } else if (action === 'person-preview-prev') {
      stepPersonPhotoPreview(-1);
    } else if (action === 'person-preview-next') {
      stepPersonPhotoPreview(1);
    } else if (action === 'person-preview-event') {
      void openEventFromPhotoPreview();
    } else if (action === 'open-mark') {
      const p = findPerson(Number(actEl.dataset.personId || '0'));
      if (p) openMarkModal(p);
    } else if (action === 'ignore-person' || action === 'block-person') {
      const p = findPerson(Number(actEl.dataset.personId || '0'));
      if (!p) return;
      const isIgnore = action === 'ignore-person';
      const label = isIgnore ? '忽略' : '拉黑';
      // T9：抽屉与卡片的忽略/拉黑统一二次确认
      void askConfirm(
        `${label}人物`,
        `将把「${p.name || '未标记人物'}」设为${isIgnore ? '已忽略' : '已拉黑'}${isIgnore ? '（不再提醒，也不参与识别）' : '（识别到会持续提醒）'}，之后可在「全部」列表恢复为待辨认。确定继续吗？`,
        `确认${label}`,
      ).then((ok) => {
        if (ok) void doPersonAction(p, isIgnore ? 'ignore' : 'block');
      });
    } else if (action === 'restore-person') {
      const p = findPerson(Number(actEl.dataset.personId || '0'));
      if (p) void doPersonAction(p, 'restore');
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
    } else if (action === 'probe-camera-source') {
      void probeCameraSourceDraft(actEl);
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
    } else if (action === 'toggle-sidebar') {
      toggleSidebar();
    } else if (action === 'open-update-modal') {
      openUpdateModal();
    } else if (action === 'close-update-modal') {
      closeUpdateModal();
    } else if (action === 'sidebar-version-click') {
      openVersionEntry();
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
      if (target.closest('input, button, select, a, .check-cell')) return;
      const id = Number(actEl.dataset.id || '0');
      if (S.eventSelectMode) {
        S.selectedEventIds = toggleManyIds(S.selectedEventIds, [id], !S.selectedEventIds.has(id));
        renderEvents();
        return;
      }
      const row = S.events.find((e) => e.id === id);
      if (!row) return;
      if (row.snapshot_path || row.video_path) {
        openMedia({
          jpg: row.snapshot_path || '',
          mp4: row.video_path || '',
          title: eventTitle(row),
          sub: `${fmtFull(row.ts_ms)} · ${eventSub(row)}`,
          eventId: row.id,
        });
      } else {
        toast('该事件没有抓拍图片或录像');
      }
    } else if (action === 'delete-single-event') {
      ev.preventDefault();
      ev.stopPropagation();
      const id = Number(actEl.dataset.eventId || '0');
      void confirmAndDeleteEvents([id], { deletePhotos: true, deleteVideos: true });
    } else if (action === 'events-apply-filter') {
      applyEventFilterInputs();
    } else if (action === 'events-reset-filter') {
      resetEventFilter();
    } else if (action === 'events-toggle-select') {
      S.eventSelectMode = !S.eventSelectMode;
      if (!S.eventSelectMode) S.selectedEventIds.clear();
      renderEvents();
    } else if (action === 'events-select-none') {
      S.selectedEventIds.clear();
      renderEvents();
    } else if (action === 'events-select-filtered') {
      void selectFilteredEvents();
    } else if (action === 'events-delete-selected') {
      void confirmAndDeleteEvents(Array.from(S.selectedEventIds), { deletePhotos: delOptPhotos, deleteVideos: delOptVideos });
    } else if (action === 'events-clean-older') {
      void cleanOlderEvents();
    } else if (action === 'run-storage-cleanup-now') {
      void runStorageCleanupNow(actEl as HTMLButtonElement);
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
      if (!$('confirm-modal').hidden) {
        settleConfirm(false);
        return;
      }
      if (!$('person-photo-preview').hidden) {
        closePersonPhotoPreview();
        return;
      }
      if (!$('person-drawer').hidden) {
        closePersonDetail();
        return;
      }
      if (!$('update-modal').hidden) {
        closeUpdateModal();
        return;
      }
      closeModal();
      closeMarkModal();
      settleConfirm(false);
    }
    if ((ev.key === 'ArrowLeft' || ev.key === 'ArrowRight') && !$('person-photo-preview').hidden) {
      ev.preventDefault();
      stepPersonPhotoPreview(ev.key === 'ArrowLeft' ? -1 : 1);
    }
    if (ev.key === 'Enter' && (ev.target as HTMLElement | null)?.id === 'event-filter-q') {
      ev.preventDefault();
      applyEventFilterInputs();
      return;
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
    if (t instanceof HTMLInputElement && t.hasAttribute('data-event-check')) {
      const id = Number(t.dataset.eventCheck || '0');
      S.selectedEventIds = toggleManyIds(S.selectedEventIds, [id], t.checked);
      renderEvents();
      return;
    }
    if (t instanceof HTMLInputElement && t.id === 'event-select-page') {
      S.selectedEventIds = toggleManyIds(S.selectedEventIds, S.events.map((e) => e.id), t.checked);
      renderEvents();
      return;
    }
    if (t instanceof HTMLInputElement && t.id === 'del-opt-photos') {
      delOptPhotos = t.checked;
      return;
    }
    if (t instanceof HTMLInputElement && t.id === 'del-opt-videos') {
      delOptVideos = t.checked;
      return;
    }
    if (t instanceof HTMLSelectElement && t.id === 'event-clean-days') {
      const btn = document.getElementById('event-clean-older-btn');
      if (btn) btn.textContent = `清理 ${t.value} 天前`;
    }
    if (t instanceof HTMLSelectElement) syncWizardInput(t);
    if (t instanceof HTMLInputElement && t.id === 'pd-avatar-lock') {
      void onAvatarLockChange(t);
    }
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
  initSidebar();
  initEvents();
  void initialLoad();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', init);
} else {
  init();
}
