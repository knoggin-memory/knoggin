// SPDX-License-Identifier: AGPL-3.0-only
// What the Snapshots screen draws from the API's snapshot shapes: names in local time,
// chips, the Stays column, who keeps one, who may do what, and where folded hours go.
import type { FoldedHour, Snapshot, WhoView } from './api/shapes';
import { dayMonth, dayMonthTime } from './format';

const HOUR = 3_600_000;
const DAY = 24 * HOUR;

const KIND: Record<string, string> = { automatic: 'Automatic', manual: 'Manual', before_restore: 'Before restore' };

/** The name to show: its own, or the default drawn in local time (the API sends it in UTC). */
export function displayName(s: Snapshot, timeZone?: string): string {
  if (!s.nameIsDefault) return s.name;
  const at = s.kind === 'automatic' ? s.takenAt : (s.markedAt ?? s.takenAt);
  return `${KIND[s.kind] ?? 'Snapshot'}, ${dayMonthTime(at, timeZone)}`;
}

/** The chips of a row. Automatic snapshots have none of their own. */
export function chips(s: Snapshot): string[] {
  return [...(s.kind === 'automatic' ? [] : [KIND[s.kind] ?? s.kind]), ...(s.kept ? ['Kept'] : [])];
}

/** The Stays column. */
export function staysText(s: Snapshot, timeZone?: string): string {
  const t = s.staysUntil;
  switch (s.stays) {
    case 'latest':
      return 'Latest';
    case 'kept':
      return 'Kept';
    case 'until':
      return t ? `until ${dayMonth(t, timeZone)}` : 'Kept';
    case 'removing':
      return t ? `removed ${dayMonthTime(t, timeZone)}` : 'removed at the next clean-up';
    default:
      return t ? `may thin out before ${dayMonth(t, timeZone)}` : 'may thin out at any time';
  }
}

/** The hover text of a kept snapshot. */
export function keptTitle(s: Snapshot, timeZone?: string): string {
  const by = s.keptBy;
  if (!s.kept || !by) return '';
  switch (by.kind) {
    case 'server_admin':
      return 'Kept by the server admin';
    case 'removed_user':
      return 'Kept by a removed user';
    case 'set':
      return by.name ? `Kept as part of ${by.name}` : 'Kept as part of a snapshot of all stores';
    case 'key':
      return by.name ? `Kept by the key ${by.name}` : 'Kept by a key';
    default:
      return s.keptAt ? `Kept by ${by.name ?? 'you'} on ${dayMonth(s.keptAt, timeZone)}` : `Kept by ${by.name ?? 'you'}`;
  }
}

/** Who asked for a restore, in the restored banner. */
export function whoText(w: WhoView): string {
  switch (w.kind) {
    case 'server_admin':
      return 'the server admin';
    case 'removed_user':
      return 'a removed user';
    case 'key':
      return w.name ? `the key ${w.name}` : 'a key';
    default:
      return w.name ?? 'you';
  }
}

export type Role = 'owner' | 'app_admin' | 'editor' | 'viewer' | 'server_admin';

/** The reader's role on a store. Locally the owner is whoever runs `knoggin open`; a cookie
 *  session at the public address may only look. On a server, every store of one's own is
 *  owned; a server admin reaches other people's. */
export function roleOf(r: { local: boolean; remoteLocal: boolean; own: boolean; isAdmin: boolean }): Role {
  if (r.local) return r.remoteLocal ? 'viewer' : 'owner';
  return r.own ? 'owner' : r.isAdmin ? 'server_admin' : 'viewer';
}

/** What a role may do: `manage` (snapshot now, keep, delete, restore), and `text` (rename and
 *  edit notes, only where the reader can read the store). */
export function controls(role: Role): { manage: boolean; text: boolean } {
  const member = role === 'owner' || role === 'app_admin';
  return { manage: member || role === 'server_admin', text: member };
}

export type Row = { kind: 'snapshot'; snapshot: Snapshot } | { kind: 'fold'; hour: string; count: number };

/** The rows of the table, newest first: each folded hour sits under the snapshots of its
 *  hour, before the first older one. */
export function withFolds(items: Snapshot[], folded: FoldedHour[]): Row[] {
  const folds = [...folded].sort((a, b) => Date.parse(b.hour) - Date.parse(a.hour));
  const rows: Row[] = [];
  let f = 0;
  for (const s of items) {
    while (f < folds.length && Date.parse(s.takenAt) < Date.parse(folds[f].hour)) rows.push({ kind: 'fold', ...folds[f++] });
    rows.push({ kind: 'snapshot', snapshot: s });
  }
  while (f < folds.length) rows.push({ kind: 'fold', ...folds[f++] });
  return rows;
}

/** Whether no window of thinning holds the snapshot any more once nobody keeps it: past its
 *  last hourly and daily window and, for a manual or before-restore one, its own time.
 *  ponytail: by time alone; a point inside its windows that another point outranks is also
 *  released to a 24-hour removal, and the row shows that after the change. */
export function pastWindows(s: Snapshot, retentionDays: number, now = Date.now()): boolean {
  const t = Math.min(Date.parse(s.takenAt), now);
  const windowsEnd = Math.max(t + DAY, Math.floor(t / DAY) * DAY + retentionDays * DAY);
  const marked = s.kind === 'automatic' ? 0 : Date.parse(s.markedAt ?? s.takenAt) + retentionDays * DAY;
  return now >= windowsEnd && now >= marked;
}
