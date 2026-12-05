// SPDX-License-Identifier: AGPL-3.0-only
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { cleanupDelayed, containersPerUser, forgetEffect, lockSentence, modelCause, NOT_SAVED, restoreFailed, signInError, snapshotRefusal, SNAPSHOTS, usedOf } from './sentences';
import { appConnect, setupSteps, TABS, type Tab } from './setup';
import { dayLabel, safeReturnTo, who } from './session.svelte';
import { resolveTheme } from './prefs.svelte';

describe('fixed sentences', () => {
  it('locked stores, server and local', () => {
    expect(lockSentence('master_key_missing', true).text).toBe('Knoggin cannot find the key that protects this store. Whoever runs this server must put the key back.');
    expect(lockSentence('format_too_new', false).text).toBe('This store was saved by a newer version of Knoggin. Upgrade Knoggin to open it.');
    expect(lockSentence('out_of_memory', true).text).toBe('This store is larger than the memory it is allowed. Whoever runs this server can raise the limit.');
    expect(lockSentence('state_unreadable', false).text).toBe('Knoggin’s own records could not be read. Stop Knoggin, then run knoggin state use-previous.');
    expect(lockSentence('state_rolled_back', false)).toEqual({ text: 'Knoggin’s own records are older than the newest copy this computer has seen, or it has lost track of the newest. If you restored a backup on purpose, stop Knoggin, then run knoggin state accept-restore.', guide: false });
  });
  it('ends with a link to the recovery guide where the sentence names it', () => {
    expect(lockSentence('state_missing', false)).toEqual({ text: 'Knoggin’s own records are missing, but your stores are still here. See the ', guide: true });
    expect(lockSentence('snapshot_unreadable', false).guide).toBe(true);
    expect(lockSentence('snapshot_unreadable', true).guide).toBe(false);
  });
  it('every restore failure reason has a sentence, and any other reads as unknown', () => {
    const banner = (why: string) => `That snapshot could not be used (${why}). The store is unchanged.`;
    expect(restoreFailed('snapshot_unreadable')).toBe(banner('it could not be read'));
    expect(restoreFailed('snapshot_missing')).toBe(banner('it no longer exists'));
    expect(restoreFailed('out_of_memory')).toBe(banner('it is too large for this server'));
    expect(restoreFailed('format_too_new')).toBe(banner('it was made by a newer version'));
    expect(restoreFailed('key_unavailable')).toBe(banner('its key could not be opened'));
    expect(restoreFailed('forgot_meanwhile')).toBe(banner('a memory was forgotten after you asked, and restoring would bring it back'));
    expect(restoreFailed('unknown')).toBe(banner('the cause is not known'));
    expect(restoreFailed('something_new')).toBe(restoreFailed('unknown'));
    expect(restoreFailed(null)).toBe(restoreFailed('unknown'));
  });
  it('why the clean-up after a forget is delayed', () => {
    const banner = (why: string) => `Clean-up after a forget is delayed. ${why} Older snapshots still hold the forgotten memory until it finishes.`;
    expect(cleanupDelayed('upload_budget')).toBe(banner('This server has used its upload allowance for this hour.'));
    expect(cleanupDelayed('storage_unavailable')).toBe(banner('Snapshot storage cannot be reached.'));
    expect(cleanupDelayed('store_locked')).toBe(banner('This store cannot be opened.'));
    expect(cleanupDelayed('waiting_for_store')).toBe('Clean-up after a forget is delayed. The store is closed. The undo window starts when the full copy is saved. Older snapshots become eligible for removal when the window ends.');
    expect(cleanupDelayed(null)).toBe(banner('Knoggin keeps trying.'));
    expect(cleanupDelayed('anything_else')).toBe(banner('Knoggin keeps trying.'));
  });
  it('the Snapshots screen, its banners and its dialogs', () => {
    const text = (parts: string[]) => parts.join('');
    expect(SNAPSHOTS.intro('7 days')).toBe('Knoggin saves a snapshot of this store a few seconds after every change. Snapshots stay for 7 days and thin out as they age. Keep one to hold on to it.');
    expect(SNAPSHOTS.empty).toBe('No snapshots yet.');
    expect(SNAPSHOTS.lookOnly).toBe('Only the owner or an app admin can keep or restore snapshots.');
    expect(SNAPSHOTS.restoring('Before the cleanup', '26 Nov 09:12')).toEqual(['Restoring to ', 'Before the cleanup', ' (26 Nov 09:12)… Writes wait until it is done.']);
    expect(text(SNAPSHOTS.restored('Before the cleanup', '26 Nov 09:12', 'you', { name: 'Before restore, 27 Nov 14:05', until: '4 Dec' }))).toBe(
      'Restored to Before the cleanup (26 Nov 09:12) by you. What was saved after that point is in the snapshot Before restore, 27 Nov 14:05 until 4 Dec.',
    );
    expect(SNAPSHOTS.restored('Before the cleanup', '26 Nov 09:12', 'you', { name: 'Before restore, 27 Nov 14:05', until: '4 Dec' })[3]).toBe('Before restore, 27 Nov 14:05');
    expect(text(SNAPSHOTS.restored('Before the cleanup', '26 Nov 09:12', 'the server admin'))).toBe('Restored to Before the cleanup (26 Nov 09:12) by the server admin.');
    expect(text(SNAPSHOTS.expired('Before the cleanup'))).toBe('The restore to Before the cleanup was dropped because that snapshot was removed first. The store is unchanged.');
    expect(SNAPSHOTS.forgetWaiting('27 Nov 14:05', '28 Nov 15:00')).toBe(
      'A memory was forgotten on 27 Nov 14:05. Snapshots from before then are removed on 28 Nov 15:00, kept ones too. Restoring one before then brings the forgotten memory back.',
    );
    expect(SNAPSHOTS.forgetWaiting(null, '28 Nov 15:00')).toMatch(/^A memory was forgotten recently\. /);
    expect(SNAPSHOTS.forgetWaiting(null, null)).toBe(
      'A memory was forgotten recently. After a new snapshot is saved, older snapshots stay for the undo window, kept ones too. Restoring an older snapshot brings the forgotten memory back.',
    );
    expect(SNAPSHOTS.manualLimit(20, '4 Dec')).toBe('This store already has 20 manual snapshots. Delete one, or wait until 4 Dec when the oldest expires.');
    expect(text(SNAPSHOTS.unchanged('Manual, 27 Nov 14:05'))).toBe('Nothing has changed since Manual, 27 Nov 14:05. No new snapshot was made.');
    expect(SNAPSHOTS.stopKeeping('28 Nov 14:05')).toBe('Nothing else holds this snapshot. It will be removed on 28 Nov 14:05. You can keep it again until then.');
    expect(SNAPSHOTS.deleteTitle('Before the cleanup')).toBe('Delete Before the cleanup?');
    expect(SNAPSHOTS.deleteBody('28 Nov 14:05')).toBe('It is removed on 28 Nov 14:05. You can undo this until then. Later snapshots that build on it keep working.');
    expect(SNAPSHOTS.restoreTitle('work-agent', 'Before the cleanup', '26 Nov 09:12')).toBe('Restore work-agent to Before the cleanup (26 Nov 09:12)?');
    expect(SNAPSHOTS.restorePoints('4 Dec')).toEqual([
      'The store goes back to how it was then. Changes made after that point are undone.',
      'Knoggin first saves the store as it is now and holds that snapshot until 4 Dec. Undo restore brings it back.',
      'Agents using this store wait a few seconds while it restores.',
      'Keys, people and the app’s name do not change.',
    ]);
    expect(SNAPSHOTS.bringsBack('27 Nov 14:05')).toBe('This brings back memories that were forgotten on 27 Nov 14:05.');
    expect(SNAPSHOTS.keptGoToo(3, 7)).toBe('This also removes 3 kept snapshots when the 7 days are over.');
    expect(SNAPSHOTS.keptGoToo(1, 1)).toBe('This also removes 1 kept snapshot when the day is over.');
  });
  it('refused snapshot actions', () => {
    expect(snapshotRefusal('would_undo_forget')).toBe('This snapshot is from before a forget. Restoring it brings the forgotten memories back.');
    expect(snapshotRefusal('snapshot_gone')).toBe('That snapshot was just removed.');
    for (const reason of ['restore_in_progress', 'below_floor', 'snapshot_limit']) {
      expect(snapshotRefusal(reason)).not.toBeNull();
    }
    expect(snapshotRefusal('quota')).toBeNull();
  });
  it('sign-in failures say install on a local install', () => {
    expect(signInError('not_allowed', true)).toBe('This account is not allowed to use this Knoggin server. Ask whoever runs it.');
    expect(signInError('account_removed', false)).toBe('This account was removed from this Knoggin install.');
    expect(signInError('state_mismatch', true)).toBe('This sign-in link has expired. Start again.');
  });
  it('storage used, in MiB below a GiB and GiB above', () => {
    expect(usedOf({ usedBytes: 1.5 * 1024 * 1024, limitBytes: 256 * 1024 * 1024 })).toBe('1.5 MiB of 256.0 MiB used');
    expect(usedOf({ usedBytes: 1536 * 1024 * 1024, limitBytes: 2048 * 1024 * 1024 })).toBe('1.5 GiB of 2.0 GiB used');
  });
  it('too many app containers, to the owner and to anyone else', () => {
    expect(containersPerUser(true)).toBe('Too many of your isolated and shared apps are open at once. Try again in a few minutes.');
    expect(containersPerUser(false)).toBe('This app cannot start right now because its owner has too many apps running. Try again in a few minutes.');
  });
  it('a forget: what it does, and one not saved yet', () => {
    expect(forgetEffect(true)).toBe('This memory is removed from the store now. Older snapshots keep it for a day, in which whoever runs this server can bring it back; then they are removed.');
    expect(forgetEffect(false)).toBe('This memory is removed from the store now. Older snapshot files keep it for a day; then they are removed.');
    expect(NOT_SAVED).toBe('Forgotten, but not saved yet. Knoggin keeps trying; forget it again to wait for the save.');
  });
  it('one short cause for a model that is not available', () => {
    expect(modelCause('hash_mismatch')).toBe('The model files are missing or damaged. ');
    expect(modelCause('offline')).toBe('No connection. ');
  });
});

describe('names and dates', () => {
  it('falls back to the email, then "User" and 8 characters of the ID', () => {
    expect(who({ id: '0193b7c2-5e1a', name: 'Maya Okafor', email: 'm@x' })).toEqual({ text: 'Maya Okafor', initials: 'MO' });
    expect(who({ id: '0193b7c2-5e1a', name: null, email: 'r.costa@x' })).toEqual({ text: 'r.costa@x', initials: 'R' });
    expect(who({ id: '0193b7c2-5e1a', name: null, email: null })).toEqual({ text: 'User 0193b7c2', initials: 'U' });
  });
  it('shows today, yesterday or the date for a UTC date', () => {
    const now = new Date('2026-11-25T01:00:00Z');
    expect(dayLabel('2026-11-25', now)).toBe('today');
    expect(dayLabel('2026-11-24', now)).toBe('yesterday');
    expect(dayLabel('2026-11-02', now)).toBe('Nov 2, 2026');
    expect(dayLabel(null, now)).toBe('Never');
  });
  it('System follows the device', () => {
    expect(resolveTheme('system', true)).toBe('dark');
    expect(resolveTheme('system', false)).toBe('light');
    expect(resolveTheme('light', true)).toBe('light');
  });
});

describe('set-up steps', () => {
  const base = { app: null, addressForm: false, signInOn: false, publicUrl: 'https://m.example', mcpUrl: 'https://m.example/mcp', version: '0.1.0', keysElsewhere: false };
  it('claude.ai needs sign-in on a server and an internet address locally', () => {
    expect(setupSteps({ ...base, tab: 'claude-ai', addressForm: true })[0].text).toBe('claude.ai connects only when sign-in is on. Whoever runs this server can turn it on. ');
    expect(setupSteps({ ...base, tab: 'chatgpt' })[0].text).toMatch(/^ChatGPT needs an address it can reach from the internet, with sign-in on\./);
    expect(setupSteps({ ...base, tab: 'claude-ai', signInOn: true }).some((s) => s.code === 'https://m.example/mcp')).toBe(true);
  });
  it('the plugin tab gives the plugin address or the local command, and the pinned installer', () => {
    const server = setupSteps({ ...base, tab: 'plugin', addressForm: true });
    expect(server.map((s) => s.code)).toContain('https://m.example/mcp/plugin');
    expect(server.map((s) => s.code)).toContain('uvx knoggin@0.1.0 init --server https://m.example');
    expect(setupSteps({ ...base, tab: 'plugin' }).map((s) => s.code)).toContain('uvx knoggin@0.1.0 init');
  });
  it('gives the commands and config of integrations/connectors, with this address', () => {
    const connector = (f: string) => readFileSync(join(import.meta.dirname, '../../../integrations/connectors', f), 'utf8').replaceAll('https://memory.example.com/mcp', 'https://m.example/mcp');
    const codes = (tab: Tab, sv: boolean) => setupSteps({ ...base, tab, addressForm: sv, signInOn: true }).flatMap((s) => (s.code ? [s.code] : []));
    for (const tab of ['claude-code', 'codex'] as const)
      for (const sv of [false, true]) for (const code of codes(tab, sv)) expect(connector(`${tab}/README.md`)).toContain(code);
    expect(codes('claude-code', false)).toEqual(['claude mcp add --scope user knoggin -- knoggin mcp']);
    expect(codes('cursor', false)).toEqual([connector('cursor/local.json').trimEnd()]);
    expect(codes('cursor', true)).toEqual([connector('cursor/server.json').trimEnd()]);
  });
  it('without an address (no TCP listener) every tab gives the local command and no address', () => {
    const none = { ...base, publicUrl: null, mcpUrl: null };
    for (const { id } of TABS)
      for (const addressForm of [false, true])
        for (const app of [null, 'Support bot']) {
          const steps = setupSteps({ ...none, tab: id, addressForm, app });
          expect(steps.length).toBeGreaterThan(0);
          for (const s of steps) {
            expect(s.text).not.toMatch(/null|http/);
            expect(s.code ?? '').not.toMatch(/null|http|KNOGGIN_BASE_URL/);
          }
        }
    expect(setupSteps({ ...none, tab: 'claude-code', addressForm: true }).map((s) => s.code)).toEqual(['claude mcp add --scope user knoggin -- knoggin mcp']);
    const app = setupSteps({ ...none, tab: 'claude-code', app: 'Support bot' });
    expect(app.map((s) => s.text)).toContain('For the Python SDK, give the agent the key. On this machine no address is needed.');
    expect(app.map((s) => s.code)).toContain('KNOGGIN_API_KEY=<key>');
  });
  it('the app page gives an address only where there is one', () => {
    const lead = 'Agents reach this app with one of its keys. A key reaches this store and nothing else.';
    expect(appConnect({ server: false, remoteLocal: false, publicUrl: null, mcpUrl: null })).toEqual({ env: 'KNOGGIN_API_KEY=<key>', text: `${lead} On this machine no address is needed.` });
    expect(appConnect({ server: false, remoteLocal: false, publicUrl: 'http://127.0.0.1:7690', mcpUrl: 'http://127.0.0.1:7690/mcp' })).toEqual({ env: 'KNOGGIN_API_KEY=<key>', text: `${lead} On this machine no address is needed.` });
    expect(appConnect({ server: false, remoteLocal: true, publicUrl: 'https://t.example', mcpUrl: 'https://t.example/mcp' })).toEqual({ env: 'KNOGGIN_BASE_URL=https://t.example\nKNOGGIN_API_KEY=<key>', text: `${lead} MCP address: https://t.example/mcp` });
    expect(appConnect({ server: true, remoteLocal: false, publicUrl: 'https://m.example', mcpUrl: 'https://m.example/mcp' })).toEqual({ env: 'KNOGGIN_BASE_URL=https://m.example\nKNOGGIN_API_KEY=<key>', text: lead });
  });
  it('an app never shows a key, and says where keys are made at a public address', () => {
    const steps = setupSteps({ ...base, tab: 'claude-code', app: 'Support bot', addressForm: true, keysElsewhere: true });
    expect(steps[0].keysElsewhere).toBe(true);
    expect(steps.every((s) => !s.code || !s.code.includes('knoggin_live_'))).toBe(true);
    expect(steps.map((s) => s.code)).toContain('KNOGGIN_BASE_URL=https://m.example\nKNOGGIN_API_KEY=<key>');
  });
});

describe('return_to', () => {
  it('follows a path on this site and nothing else', () => {
    for (const ok of ['/', '/explore', '/apps/x?tab=keys#a']) expect(safeReturnTo(ok)).toBe(ok);
    for (const bad of [null, '', 'map', '//evil.example', '/\\evil.example', '/a\\b', 'https://evil.example', '/a\nb', 'javascript:alert(1)']) expect(safeReturnTo(bad)).toBe('/map');
  });
});
