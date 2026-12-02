// SPDX-License-Identifier: AGPL-3.0-only
import { dayMonthTime } from '$lib/format';
import type { SnapshotSet } from '$lib/api/types/SnapshotSet';
import type { ScopeRestoreStore } from '$lib/api/types/ScopeRestoreStore';

export function setName(set: SnapshotSet): string {
  return set.nameIsDefault ? `All stores, ${dayMonthTime(set.takenAt)}` : set.name;
}

const reasons: Record<string, string> = {
  deleted: 'Scheduled for deletion.',
  shared: 'Shared app. Restore it from its own screen.',
  restore_in_progress: 'A restore is already running.',
  not_in_set: 'This set has no snapshot for this store.',
  no_snapshot_before: 'There is no snapshot from that time.',
  would_undo_forget: 'Would bring back forgotten memories.',
  changed_since_preview: 'The restore point changed after the preview.',
  restored_again: 'A later restore took place.',
  anything_else: 'Knoggin could not restore this store.',
  permission_denied: 'You can no longer restore this store.',
  snapshot_gone: 'That snapshot was just removed.',
  nothing_to_undo: 'This store has no restore to undo.',
  quota: 'The store has reached its storage allowance.',
};

export function scopeReason(reason: string | null): string {
  return reason ? (reasons[reason] ?? reasons.anything_else) : '';
}

export function scopePickTime(row: ScopeRestoreStore, at?: string | null): string {
  if (row.state === 'unchanged') return 'No change';
  if (row.state === 'skipped' || row.state === 'failed') return 'Not restored';
  const time = row.snapshot?.takenAt;
  if (!time) return '—';
  const minutes = at ? Math.floor((Date.parse(at) - Date.parse(time)) / 60_000) : 0;
  const amount = minutes >= 60 ? Math.floor(minutes / 60) : minutes;
  const unit = minutes >= 60 ? 'hour' : 'minute';
  const gap = `${amount} ${unit}${amount === 1 ? '' : 's'}`;
  return `${dayMonthTime(time)}${minutes > 0 ? ` (${gap} before the time you picked)` : ''}`;
}

/** The value accepted by a datetime-local input, in the browser's time zone. */
export function localMinute(ms: number): string {
  const d = new Date(ms);
  return new Date(ms - d.getTimezoneOffset() * 60_000).toISOString().slice(0, 16);
}
