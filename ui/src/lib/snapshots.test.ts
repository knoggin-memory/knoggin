// SPDX-License-Identifier: AGPL-3.0-only
import { describe, expect, it } from 'vitest';
import type { Snapshot } from './api/shapes';
import { chips, controls, displayName, keptTitle, isStoreId, roleOf, staysText, whoText, withFolds } from './snapshots';

const UTC = 'UTC';
const snap = (over: Partial<Snapshot> = {}): Snapshot => ({
  id: '0000000003-0000000007',
  storeId: '0193a204-1d6b-7e42-a8c1-5f90b2e47a3c',
  name: 'Automatic, 2026-11-26 09:12 UTC',
  nameIsDefault: true,
  note: null,
  kind: 'automatic',
  takenAt: '2026-11-26T09:12:40Z',
  markedAt: null,
  restoreBytes: 2048,
  kept: false,
  canReleaseKeep: false,
  keptBy: null,
  keptAt: null,
  releaseRemoves: false,
  createdBy: null,
  setIds: [],
  stays: 'thinning',
  staysUntil: '2026-12-03T00:00:00Z',
  removeBecause: null,
  holdsForgotten: false,
  retainedBecause: ['daily'],
  storage: { kind: 'full', sizeBytes: 2048, basedOn: null },
  ...over,
});

describe('snapshot rows', () => {
  it('draws a default name in local time from the time that names it', () => {
    expect(displayName(snap(), UTC)).toBe('Automatic, 26 Nov 09:12');
    expect(displayName(snap({ kind: 'manual', markedAt: '2026-11-27T14:05:00Z' }), UTC)).toBe('Manual, 27 Nov 14:05');
    expect(displayName(snap({ kind: 'before_restore', markedAt: '2026-11-27T14:05:00Z' }), UTC)).toBe('Before restore, 27 Nov 14:05');
    expect(displayName(snap({ name: 'Before the cleanup', nameIsDefault: false }), UTC)).toBe('Before the cleanup');
  });

  it('chips: Manual, Before restore and Kept; automatic ones have none of their own', () => {
    expect(chips(snap())).toEqual([]);
    expect(chips(snap({ kind: 'manual', kept: true }))).toEqual(['Manual', 'Kept']);
    expect(chips(snap({ kind: 'before_restore' }))).toEqual(['Before restore']);
  });

  it('the Stays labels', () => {
    expect(staysText(snap({ stays: 'latest', staysUntil: null }), UTC)).toBe('Latest');
    expect(staysText(snap({ stays: 'kept', staysUntil: null }), UTC)).toBe('Kept');
    expect(staysText(snap({ stays: 'until', staysUntil: '2026-12-04T09:12:00Z' }), UTC)).toBe('until 4 Dec');
    expect(staysText(snap({ stays: 'thinning', staysUntil: '2026-12-04T00:00:00Z' }), UTC)).toBe('may thin out before 4 Dec');
    expect(staysText(snap({ stays: 'thinning', staysUntil: null }), UTC)).toBe('may thin out at any time');
    expect(staysText(snap({ stays: 'removing', staysUntil: '2026-11-28T14:05:00Z', removeBecause: 'deleted' }), UTC)).toBe('removed 28 Nov 14:05');
    expect(staysText(snap({ stays: 'removing', staysUntil: null, removeBecause: 'expired' }), UTC)).toBe('removed at the next clean-up');
  });

  it('says who keeps a snapshot', () => {
    const kept = (kind: string, name: string | null = null) => snap({ kept: true, keptBy: { kind, name }, keptAt: '2026-11-27T14:05:11Z' });
    expect(keptTitle(kept('local'), UTC)).toBe('Kept by you on 27 Nov');
    expect(keptTitle(kept('user'), UTC)).toBe('Kept by you on 27 Nov');
    expect(keptTitle(kept('user', 'Ada'), UTC)).toBe('Kept by Ada on 27 Nov');
    expect(keptTitle(kept('server_admin'), UTC)).toBe('Kept by the server admin');
    expect(keptTitle(kept('removed_user'), UTC)).toBe('Kept by a removed user');
    expect(keptTitle(kept('set', 'All stores, 27 Nov 14:05'), UTC)).toBe('Kept as part of All stores, 27 Nov 14:05');
    expect(keptTitle(snap(), UTC)).toBe('');
    expect(whoText({ kind: 'local', name: null })).toBe('you');
    expect(whoText({ kind: 'server_admin', name: null })).toBe('the server admin');
  });
});

describe('who may do what', () => {
  it('maps each role to its controls', () => {
    expect(controls('owner')).toEqual({ manage: true, text: true });
    expect(controls('admin')).toEqual({ manage: true, text: true });
    expect(controls('server_admin')).toEqual({ manage: true, text: false });
    expect(controls('server_admin_member')).toEqual({ manage: true, text: true });
    expect(controls('editor')).toEqual({ manage: false, text: false });
    expect(controls('viewer')).toEqual({ manage: false, text: false });
  });
  it('the owner of a local install, a cookie session at its public address, and a server', () => {
    expect(roleOf({ local: true, remoteLocal: false, role: 'owner', isAdmin: false })).toBe('owner');
    expect(roleOf({ local: true, remoteLocal: true, role: 'owner', isAdmin: false })).toBe('viewer');
    expect(roleOf({ local: false, remoteLocal: false, role: 'owner', isAdmin: true })).toBe('owner');
    expect(roleOf({ local: false, remoteLocal: false, isAdmin: true })).toBe('server_admin');
    expect(roleOf({ local: false, remoteLocal: false, isAdmin: false })).toBe('viewer');
    expect(roleOf({ local: false, remoteLocal: false, role: 'admin', isAdmin: false })).toBe('admin');
    expect(roleOf({ local: false, remoteLocal: false, role: 'editor', isAdmin: false })).toBe('editor');
    expect(roleOf({ local: false, remoteLocal: false, role: 'viewer', isAdmin: false })).toBe('viewer');
    expect(roleOf({ local: false, remoteLocal: false, role: 'viewer', isAdmin: true })).toBe('server_admin_member');
  });
});

describe('folded hours', () => {
  it('sit under the snapshots of their hour, before the first older one', () => {
    const at = (t: string, id: string) => snap({ id, takenAt: t });
    const items = [at('2026-11-27T15:20:00Z', 'a'), at('2026-11-27T14:50:00Z', 'b'), at('2026-11-27T12:10:00Z', 'c')];
    const rows = withFolds(items, [
      { hour: '2026-11-27T11:00:00Z', count: 2 },
      { hour: '2026-11-27T14:00:00Z', count: 12 },
    ]);
    expect(rows.map((r) => (r.kind === 'fold' ? `fold ${r.hour.slice(11, 13)} ${r.count}` : r.snapshot.id))).toEqual(['a', 'b', 'fold 14 12', 'c', 'fold 11 2']);
    expect(withFolds([], [{ hour: '2026-11-27T11:00:00Z', count: 1 }])).toHaveLength(1);
  });
});

describe('store IDs', () => {
  it('takes a UUID and nothing that could reach another route', () => {
    expect(isStoreId('0b5a7c1e-3f2d-4e6a-9b8c-1d2e3f4a5b6c')).toBe(true);
    expect(isStoreId('0B5A7C1E-3F2D-4E6A-9B8C-1D2E3F4A5B6C')).toBe(true);
    for (const bad of ['', '..', '.', '../admin', '../../v1/account/undelete#', '0b5a7c1e-3f2d-4e6a-9b8c-1d2e3f4a5b6c/..', '0b5a7c1e-3f2d-4e6a-9b8c-1d2e3f4a5b6c?x', 'personal'])
      expect(isStoreId(bad), bad).toBe(false);
  });
});
