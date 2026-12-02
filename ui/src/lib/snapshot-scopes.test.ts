// SPDX-License-Identifier: AGPL-3.0-only
import { describe, expect, it } from 'vitest';
import { localMinute, scopePickTime, scopeReason } from './snapshot-scopes';
import type { ScopeRestoreStore } from './api/types/ScopeRestoreStore';

const row: ScopeRestoreStore = {
  storeId: '123',
  name: 'Notes',
  snapshot: { id: '0000000001-0000000001', takenAt: '2026-11-26T08:58:00Z' },
  state: 'ready',
  reason: null,
  bringsBackForgotten: false,
};

describe('scope preview wording', () => {
  it('shows the actual point and its gap from the requested time', () => {
    expect(scopePickTime(row, '2026-11-26T09:12:00Z')).toMatch(/14 minutes before the time you picked/);
    expect(scopePickTime(row)).not.toContain('before the time');
    expect(scopePickTime({ ...row, state: 'unchanged' })).toBe('No change');
    expect(scopePickTime({ ...row, state: 'skipped' })).toBe('Not restored');
  });

  it('explains when a shared store was left out and when a pick changed', () => {
    expect(scopeReason('shared')).toBe('Shared app. Restore it from its own screen.');
    expect(scopeReason('changed_since_preview')).toBe('The restore point changed after the preview.');
    expect(scopeReason('restored_again')).toBe('A later restore took place.');
  });

  it('sets a local minute without a time zone suffix', () => {
    expect(localMinute(new Date(2026, 10, 26, 9, 12, 42).getTime())).toBe('2026-11-26T09:12');
  });
});
