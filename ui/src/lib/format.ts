// SPDX-License-Identifier: AGPL-3.0-only
// How the UI spells words and numbers. The API sends RFC 3339 times; they
// are shown in the browser's own time zone.
const MIN = 60_000;
const HOUR = 60 * MIN;
const DAY = 24 * HOUR;

/** "just now", "14m ago", "3d ago", "2w ago", "4mo ago", "1y ago". */
export function ago(ms: number, now = Date.now()): string {
  const d = Math.max(0, now - ms);
  if (d < MIN) return 'just now';
  if (d < HOUR) return `${Math.floor(d / MIN)}m ago`;
  if (d < DAY) return `${Math.floor(d / HOUR)}h ago`;
  if (d < 14 * DAY) return `${Math.floor(d / DAY)}d ago`;
  if (d < 60 * DAY) return `${Math.floor(d / (7 * DAY))}w ago`;
  if (d < 365 * DAY) return `${Math.floor(d / (30 * DAY))}mo ago`;
  return `${Math.floor(d / (365 * DAY))}y ago`;
}

/** "in 3d", "in 2w"… for future times. */
export function inFuture(ms: number, now = Date.now()): string {
  const d = ms - now;
  if (d <= 0) return 'next sweep';
  return `in ${duration(d / DAY)}`;
}

/** Durations given in days: "16 d", "3 mo", "4 yr". */
export function duration(days: number): string {
  if (!Number.isFinite(days)) return '—';
  if (days < 1) return `${Math.max(1, Math.round(days * 24))} h`;
  if (days < 60) return `${Math.round(days)} d`;
  if (days < 730) return `${Math.round(days / 30)} mo`;
  return `${Math.round(days / 365)} yr`;
}

export const fixed2 = (x: number) => x.toFixed(2);

export function count(n: number): string {
  return n.toLocaleString('en-US');
}

export function bytes(n: number): string {
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let i = 0;
  let v = n;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v < 10 && i > 0 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

/** Truncate at a word boundary to about `max` characters with "…". */
export function truncateWords(text: string, max = 26): string {
  if (text.length <= max) return text;
  const cut = text.slice(0, max + 1);
  const space = cut.lastIndexOf(' ');
  return (space > max * 0.5 ? cut.slice(0, space) : text.slice(0, max)).trimEnd() + '…';
}

export const PHASES = ['', 'Full', 'Summary', 'Ghost', 'Removed'] as const;
export const phaseName = (code: number) => PHASES[code] ?? 'Unknown';
const PHASE_LABEL: Record<string, string> = { full: 'Full', summary: 'Summary', ghost: 'Ghost', deleted: 'Removed' };
/** "Full", "Summary", "Ghost" for a phase name; "Removed" for `deleted`. */
export const phaseLabel = (name: string) => PHASE_LABEL[name] ?? name;

/** Milliseconds for an RFC 3339 time; 0 for a missing one. */
export const ms = (t: string | null | undefined) => (t ? Date.parse(t) : 0);

/** "Nov 23, 2026", in the browser's time zone. */
export function longDate(t: string | number | null): string {
  if (t === null || t === '') return '';
  return new Date(t).toLocaleDateString('en-US', { month: 'short', day: 'numeric', year: 'numeric' });
}

/** "4 Dec", in the browser's time zone unless `timeZone` is given. */
export const dayMonth = (t: string | number, timeZone?: string) => new Date(t).toLocaleDateString('en-GB', { day: 'numeric', month: 'short', timeZone });

/** "26 Nov 09:12", in the browser's time zone unless `timeZone` is given. */
export const dayMonthTime = (t: string | number, timeZone?: string) =>
  `${dayMonth(t, timeZone)} ${new Date(t).toLocaleTimeString('en-GB', { hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZone })}`;

/** Whole days from now until `t` (at least 0), for "in 6 d" and "Deletes in 6 days". */
export function daysUntil(t: string | null, now = Date.now()): number {
  return t ? Math.max(0, Math.ceil((Date.parse(t) - now) / DAY)) : 0;
}

export const days = (n: number) => `${n} ${n === 1 ? 'day' : 'days'}`;

/** The lifetimes, in days, a new or rotated key can be given from the list. */
const KEY_LIFETIMES = [7, 30, 90, 180, 365];

/** The list's lifetimes that the server's `keyMaxDays` allows. */
export function lifetimeChoices(maxDays: number): number[] {
  return KEY_LIFETIMES.filter((d) => d <= maxDays);
}

/** "In 7 days" … "In 1 year". */
export const lifetimeLabel = (d: number) => (d === 365 ? 'In 1 year' : `In ${days(d)}`);

/** `YYYY-MM-DD` in local time, `n` days after `today`. */
export function dateIn(n: number, today = new Date()): string {
  const d = new Date(today.getFullYear(), today.getMonth(), today.getDate() + n);
  const pad = (x: number) => String(x).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

/** Whole days from `today` to a chosen `YYYY-MM-DD`, by the calendar, so a summer-time change counts no hour. */
export function daysUntilDate(date: string, today = new Date()): number {
  const [y, m, d] = date.split('-').map(Number);
  return Math.round((Date.UTC(y, m - 1, d) - Date.UTC(today.getFullYear(), today.getMonth(), today.getDate())) / DAY);
}

/** A key's own lifetime in whole days, rounded up: what a rotation keeps. */
export function keyLifetime(k: { createdAt: string; expiresAt: string }): number {
  return Math.ceil((Date.parse(k.expiresAt) - Date.parse(k.createdAt)) / DAY);
}
