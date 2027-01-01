// B3：事件筛选、批量选择与删除预览/汇总纯函数（无 DOM / Tauri 依赖，可由 Node --experimental-strip-types 直接加载）

export type UiEventFilter = {
  kindCategory: 'all' | 'owner' | 'family' | 'guest' | 'known' | 'stranger' | 'blocked' | 'ignored';
  fromDate: string;
  toDate: string;
  query: string;
};

export type BackendEventFilter = {
  kindCategory: string | null;
  fromTsMs: number | null;
  toTsMs: number | null;
  query: string | null;
};

const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;

function parseLocalDay(dateStr: string): { startMs: number; nextStartMs: number } | null {
  if (!DATE_RE.test(dateStr)) return null;
  const y = Number(dateStr.slice(0, 4));
  const m = Number(dateStr.slice(5, 7));
  const d = Number(dateStr.slice(8, 10));
  if (y < 100 || m < 1 || m > 12 || d < 1 || d > 31) return null;
  const start = new Date(y, m - 1, d);
  if (start.getFullYear() !== y || start.getMonth() !== m - 1 || start.getDate() !== d) return null;
  return { startMs: start.getTime(), nextStartMs: new Date(y, m - 1, d + 1).getTime() };
}

export function buildBackendEventFilter(f: UiEventFilter): BackendEventFilter {
  const from = parseLocalDay(f.fromDate);
  const to = parseLocalDay(f.toDate);
  const q = f.query.trim();
  return {
    kindCategory: f.kindCategory === 'all' ? null : f.kindCategory,
    fromTsMs: from ? from.startMs : null,
    toTsMs: to ? to.nextStartMs : null,
    query: q ? q : null,
  };
}

export function isDateOrderValid(f: UiEventFilter): boolean {
  const from = parseLocalDay(f.fromDate);
  const to = parseLocalDay(f.toDate);
  if (!from || !to) return true;
  return from.startMs <= to.startMs;
}

export function pageSelectionState(
  selected: ReadonlySet<number>,
  pageIds: readonly number[],
): { checked: boolean; indeterminate: boolean } {
  if (pageIds.length === 0) return { checked: false, indeterminate: false };
  let hit = 0;
  for (const id of pageIds) if (selected.has(id)) hit += 1;
  return { checked: hit === pageIds.length, indeterminate: hit > 0 && hit < pageIds.length };
}

export function toggleManyIds(
  selected: ReadonlySet<number>,
  ids: readonly number[],
  add: boolean,
): Set<number> {
  const next = new Set<number>(selected);
  for (const id of ids) {
    if (add) next.add(id);
    else next.delete(id);
  }
  return next;
}

export function fmtMb(bytes: number): string {
  const n = Number.isFinite(bytes) && bytes > 0 ? bytes : 0;
  if (n >= 1024 * 1024 * 1024) return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

export type DeletePreviewSummaryInput = {
  foundEvents: number;
  deletableEvents: number;
  skippedInProgressEvents: number;
  photoCount: number;
  photoBytes: number;
  videoCount: number;
  videoBytes: number;
  keptReferencedPhotos: number;
};

export function buildDeleteConfirmText(
  preview: DeletePreviewSummaryInput,
  deletePhotos: boolean,
  deleteVideos: boolean,
): string {
  const lines: string[] = [];
  lines.push(`共找到 ${preview.foundEvents} 条事件，本次将删除其中 ${preview.deletableEvents} 条事件记录。`);
  if (preview.skippedInProgressEvents > 0) {
    lines.push(`另有 ${preview.skippedInProgressEvents} 条事件因录像正在进行已跳过。`);
  }
  if (deletePhotos) {
    lines.push(`将移入回收站的照片：${preview.photoCount} 张（约 ${fmtMb(preview.photoBytes)}）。`);
  } else {
    lines.push('保留照片文件（仅删除事件记录）。');
  }
  if (deleteVideos) {
    lines.push(`将移入回收站的录像：${preview.videoCount} 个（约 ${fmtMb(preview.videoBytes)}）。`);
  } else {
    lines.push('保留录像文件。');
  }
  if (deletePhotos && preview.keptReferencedPhotos > 0) {
    lines.push(`另有 ${preview.keptReferencedPhotos} 张照片被人物头像或识别样本引用，已为您保留不会删除。`);
  }
  lines.push('文件将移入 Windows 回收站（清空回收站前不会真正释放磁盘空间），确认移入？');
  return lines.join('\n');
}

export type DeleteSummaryPart = {
  foundEvents: number;
  deletedEvents: number;
  deletedFiles: number;
  failedFiles: number;
  keptReferencedFiles: number;
  skippedInProgressEvents: number;
  removedOutboxRows: number;
  bytesMovedToRecycle: number;
  warnings: string[];
};

export function sumDeleteSummaries(parts: readonly DeleteSummaryPart[]): DeleteSummaryPart {
  const out: DeleteSummaryPart = {
    foundEvents: 0,
    deletedEvents: 0,
    deletedFiles: 0,
    failedFiles: 0,
    keptReferencedFiles: 0,
    skippedInProgressEvents: 0,
    removedOutboxRows: 0,
    bytesMovedToRecycle: 0,
    warnings: [],
  };
  for (const p of parts) {
    out.foundEvents += p.foundEvents;
    out.deletedEvents += p.deletedEvents;
    out.deletedFiles += p.deletedFiles;
    out.failedFiles += p.failedFiles;
    out.keptReferencedFiles += p.keptReferencedFiles;
    out.skippedInProgressEvents += p.skippedInProgressEvents;
    out.removedOutboxRows += p.removedOutboxRows;
    out.bytesMovedToRecycle += p.bytesMovedToRecycle;
    for (const w of p.warnings || []) {
      if (w && !out.warnings.includes(w)) out.warnings.push(w);
    }
  }
  return out;
}
