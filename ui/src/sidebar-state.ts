// B1：侧栏折叠与更新提示的纯函数（不依赖 DOM / Tauri，可由 Node --experimental-strip-types 直接加载）

export function resolveInitialCollapsed(stored: string | null, innerWidth: number): boolean {
  if (stored === '1') return true;
  if (stored === '0') return false;
  return innerWidth <= 900;
}

export function updateBadgeModel(opts: {
  currentVersion: string;
  hasUpdate: boolean;
  latestVersion?: string;
  collapsed?: boolean;
}): { showBadge: boolean; badgeText: string; title: string } {
  const cur = (opts.currentVersion || '').trim();
  const latest = (opts.latestVersion || '').trim();
  const showBadge = Boolean(opts.hasUpdate && latest);
  const badgeText = showBadge ? `新版 ${latest}` : '';
  const curLabel = cur ? `当前版本 ${cur}` : '当前版本未知';
  const title = showBadge
    ? `${curLabel} → 新版本 ${latest}，点击查看软件更新`
    : `${curLabel}，点击查看软件更新`;
  return { showBadge, badgeText, title };
}

export function shouldToastAutoUpdate(
  hasUpdate: boolean,
  latestVersion: string,
  lastToastedVersion: string,
): boolean {
  return Boolean(hasUpdate && latestVersion && latestVersion !== lastToastedVersion);
}
