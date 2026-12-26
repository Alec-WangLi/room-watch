// B2b：人物详情抽屉纯函数（无 DOM / Tauri 依赖，可由 node --experimental-strip-types 直接加载）

type ClosestLike = { closest(selector: string): unknown } | null;

type MergePersonLike = {
  personId: number;
  clusterId: number;
  rawName?: string | null;
  name: string;
  kindLabel?: string;
  kind?: string;
  hits?: number;
};

type PreviewVars = {
  name?: string | null;
  kindLabel?: string;
  kindCategory?: string;
  hits?: number;
};

const INTERACTIVE_SELECTOR = 'button, a, input, select, textarea, [data-action]';

export function shouldOpenPersonDetail(target: ClosestLike): boolean {
  if (!target) return false;
  if (target.closest(INTERACTIVE_SELECTOR)) return false;
  return true;
}

export function mergeTargetOptions(
  people: MergePersonLike[],
  currentPersonId: number,
): Array<{ key: string; personId: number; clusterId: number; label: string }> {
  const seen = new Set<string>();
  const out: Array<{ key: string; personId: number; clusterId: number; label: string }> = [];
  for (const p of people) {
    if (p.personId === currentPersonId) continue;
    if (p.rawName !== undefined) {
      if (p.rawName === null || p.rawName.trim() === '') continue;
    } else if (!p.name || p.name.trim() === '') {
      continue;
    }
    const key = personRequestKey(p.personId, p.clusterId);
    if (seen.has(key)) continue;
    seen.add(key);
    const displayName = (p.rawName && p.rawName.trim()) || p.name.trim();
    const kindText = p.kindLabel || p.kind || '人物';
    const hits = p.hits ?? 0;
    out.push({ key, personId: p.personId, clusterId: p.clusterId, label: `${displayName}（${kindText}，出现 ${hits} 次）` });
  }
  return out;
}

function fallbackNameByCategory(kindCategory?: string): string {
  if (kindCategory === 'owner') return '家人';
  if (kindCategory === 'stranger') return '陌生人';
  return '朋友'; // known 及其它
}

function fallbackKindByCategory(kindCategory?: string): string {
  if (kindCategory === 'owner') return '本人';
  if (kindCategory === 'known') return '熟人';
  if (kindCategory === 'stranger') return '陌生人';
  return '朋友';
}

export function renderPreviewText(template: string, vars: PreviewVars): string {
  const rawName = typeof vars.name === 'string' ? vars.name.trim() : '';
  const name = rawName || fallbackNameByCategory(vars.kindCategory);
  const kind = (vars.kindLabel && vars.kindLabel.trim()) || fallbackKindByCategory(vars.kindCategory);
  const hits = String(vars.hits ?? 1);
  return template.split('{name}').join(name).split('{kind}').join(kind).split('{hits}').join(hits).trim();
}

export function personRequestKey(personId: number, clusterId: number): string {
  return `${personId}:${clusterId}`;
}

export function shouldCloseDrawerAfterAction(
  currentKey: string | null,
  expectedKey: string,
  drawerHidden: boolean,
): boolean {
  return !drawerHidden && expectedKey !== '' && currentKey === expectedKey;
}
