// SPDX-License-Identifier: AGPL-3.0-only
// What the Snapshots screen draws from the API's snapshot shapes: names in local time,
// chips, the Stays column, who keeps one, who may do what, and where folded hours go.
import type { FoldedHour, Snapshot, StoreRole, WhoView } from './api/shapes';
import { dayMonth, dayMonthTime } from './format';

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

export type Role = StoreRole | 'server_admin' | 'server_admin_member';

/** The reader's role on a store. Locally the owner is whoever runs `knoggin open`; a cookie
 *  session at the public address may only look. Server admins can manage other
 *  stores' snapshots, and can edit names and notes where they can read memories. */
export function roleOf(r: { local: boolean; remoteLocal: boolean; role?: StoreRole; isAdmin: boolean }): Role {
  if (r.local) return r.remoteLocal ? 'viewer' : 'owner';
  if (r.role === 'owner' || r.role === 'admin' || !r.isAdmin) return r.role ?? 'viewer';
  return r.role ? 'server_admin_member' : 'server_admin';
}

/** What a role may do: `manage` (snapshot now, keep, delete, restore), and `text` (rename and
 *  edit notes, only where the reader can read the store). */
export function controls(role: Role): { manage: boolean; text: boolean } {
  const member = role === 'owner' || role === 'admin' || role === 'server_admin_member';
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

/** Whether `text` has the shape of a store ID (a UUID). Anything else, such as `..`, would
 *  lead a request built from it to another route. */
export const isStoreId = (text: string) => /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(text);
