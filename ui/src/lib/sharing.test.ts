// SPDX-License-Identifier: AGPL-3.0-only
import { describe, expect, it } from 'vitest';
import type { ApiKey, Member } from './api/shapes';
import {
  ADD_PEOPLE, KEYS_STOPPED, LEAVE_APP, REMOVE_MEMBER, REVOKE_MEMBER_KEYS, ROTATE_MAKER_LEFT, SHARING_UNAVAILABLE, SNAPSHOT_KEY_HELP,
  appChange, canManageApp, canWriteMemories, handOverTo, keysMadeBy, lostAppAccess, restoreForEveryone, savedByLabel, shareApp, sharedAppDeletion, undoUserRemoval,
} from './sharing';
import { LEAVE_SHARED_APPS } from './sentences';

const ana: Member = {
  userId: 'ana-id', name: 'Ana', email: 'ana@test.example', role: 'admin',
  joinedAt: '2026-11-27T14:00:00Z', roleSince: '2026-11-27T14:00:00Z', addedBy: null, status: 'active',
};
const key: ApiKey = {
  id: 'key-id', name: 'laptop-agent', prefix: 'testing0', permissions: ['memory:read'], createdAt: '2026-11-27T14:00:00Z',
  createdBy: { id: ana.userId, name: ana.name }, expiresAt: '2027-01-01T14:00:00Z', lastUsedOn: null, revokedAt: null, makerLeft: false,
};

describe('shared apps', () => {
  it('keeps app management and memory writing separate', () => {
    for (const role of ['owner', 'admin'] as const) {
      expect(canManageApp(role)).toBe(true);
      expect(canWriteMemories(role)).toBe(true);
    }
    expect(canManageApp('editor')).toBe(false);
    expect(canWriteMemories('editor')).toBe(true);
    expect(canManageApp('viewer')).toBe(false);
    expect(canWriteMemories('viewer')).toBe(false);
    expect(canWriteMemories()).toBe(false);
  });

  it('looks up a person or key from its credential ID', () => {
    expect(savedByLabel('session:ana-id', [ana], [key])).toBe('Ana');
    expect(savedByLabel('oauth:ana-id', [ana], [key])).toBe('Ana');
    expect(savedByLabel('api_key:key-id', [ana], [key])).toBe('key laptop-agent');
    expect(savedByLabel('session:gone', [ana], [key])).toBe('a person');
    expect(keysMadeBy([key], ana.userId)).toEqual([key]);
    expect(keysMadeBy([key], 'other-id')).toEqual([]);
  });

  it('describes a change using available names and roles', () => {
    expect(appChange({
      id: 'change', at: ana.joinedAt, actor: ana.userId, actorKey: null, asServerAdmin: false,
      action: 'member_role_changed', subject: 'other-person', detail: { from: 'viewer', to: 'editor' },
    }, [ana], [key])).toEqual({ action: 'Changed a member’s role', actor: 'Ana', context: 'Former member · Viewer → Editor' });
  });

  it('says which people a restore affects and where removal can be undone', () => {
    expect(restoreForEveryone(1)).toBe('This changes the app for everyone in it (1 person).');
    expect(restoreForEveryone(4)).toBe('This changes the app for everyone in it (4 people).');
    expect(lostAppAccess('Research')).toBe('You no longer have access to Research.');
    expect(undoUserRemoval('Ana')).toBe("Undo brings back Ana's own stores. It does not put them back into shared apps; an app admin adds them again.");
    expect(shareApp('256 MiB')).toContain('gets its own 256 MiB of storage');
    expect(shareApp(null)).not.toContain('MiB');
  });

  it('states the effects of membership and key changes', () => {
    expect(SHARING_UNAVAILABLE).toBe('Sharing needs a server with sign-in. Here, give each agent a key.');
    expect(ADD_PEOPLE).toBe('They must have signed in to this server at least once. They are added at once; no email is sent.');
    expect(REMOVE_MEMBER).toBe('They lose access at once.');
    expect(REVOKE_MEMBER_KEYS).toBe('Agents that use these keys stop working.');
    expect(LEAVE_APP).toBe('You lose access at once. An app admin can add you again.');
    expect(LEAVE_SHARED_APPS).toBe('You will leave the apps you share. They keep working for everyone else. You will not be put back if you undo.');
    expect(handOverTo('Bo', false)).toBe('Bo becomes the owner at once. You stay as an app admin.');
    expect(handOverTo('Bo', true)).toBe('Bo becomes the owner at once.');
    expect(KEYS_STOPPED).toBe("This app's keys are stopped because its owner can no longer sign in. Ask a server admin to remove them.");
    expect(ROTATE_MAKER_LEFT).toBe("Made by someone who can no longer manage this app's keys. Rotate it.");
    expect(SNAPSHOT_KEY_HELP).toBe('It can never bring back forgotten memories.');
  });

  it('distinguishes app deletion by its owner from account removal', () => {
    const owner = { id: ana.userId, name: ana.name };
    expect(sharedAppDeletion({ owner }, '4 Dec')).toBe('Deleted by Ana, erased on 4 Dec');
    expect(sharedAppDeletion({ owner, deletedWithOwner: true }, '4 Dec')).toBe('Deleted with the owner’s account, erased on 4 Dec');
  });
});
