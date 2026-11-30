// SPDX-License-Identifier: AGPL-3.0-only
import { describe, expect, it } from 'vitest';
import { ago, bytes, dateIn, daysUntilDate, duration, keyLifetime, lifetimeChoices, truncateWords } from './format';
import { isPaletteShortcut } from './palette.svelte';

const NOW = Date.UTC(2026, 10, 19, 12);
const MIN = 60_000;

describe('words', () => {
  it('relative times', () => {
    expect(ago(NOW - 10_000, NOW)).toBe('just now');
    expect(ago(NOW - 14 * MIN, NOW)).toBe('14m ago');
    expect(ago(NOW - 3 * 1440 * MIN, NOW)).toBe('3d ago');
    expect(ago(NOW - 15 * 1440 * MIN, NOW)).toBe('2w ago');
    expect(ago(NOW - 125 * 1440 * MIN, NOW)).toBe('4mo ago');
  });
  it('durations', () => {
    expect(duration(16)).toBe('16 d');
    expect(duration(95)).toBe('3 mo');
    expect(duration(1500)).toBe('4 yr');
  });
  it('bytes', () => {
    expect(bytes(512)).toBe('512 B');
    expect(bytes(1536)).toBe('1.5 KB');
  });
  it('truncates map labels at a word boundary', () => {
    expect(truncateWords('Connection bonus keeps well-linked memories in Full')).toBe('Connection bonus keeps…');
    expect(truncateWords('Short label')).toBe('Short label');
  });
});

describe('palette shortcuts', () => {
  const key = (k: string, opts: Partial<KeyboardEvent> = {}, tag = 'BODY') =>
    ({ key: k, metaKey: false, ctrlKey: false, altKey: false, target: { tagName: tag, isContentEditable: false }, ...opts }) as unknown as KeyboardEvent;
  it('⌘K, Ctrl+K and / open it', () => {
    expect(isPaletteShortcut(key('k', { metaKey: true }))).toBe(true);
    expect(isPaletteShortcut(key('K', { ctrlKey: true }))).toBe(true);
    expect(isPaletteShortcut(key('/'))).toBe(true);
  });
  it('/ in a text field types a slash', () => {
    expect(isPaletteShortcut(key('/', {}, 'INPUT'))).toBe(false);
    expect(isPaletteShortcut(key('k'))).toBe(false);
  });
});

describe('key lifetimes', () => {
  it('offers only the choices the server allows', () => {
    expect(lifetimeChoices(365)).toEqual([7, 30, 90, 180, 365]);
    expect(lifetimeChoices(3650)).toEqual([7, 30, 90, 180, 365]);
    expect(lifetimeChoices(90)).toEqual([7, 30, 90]);
    expect(lifetimeChoices(30)).toEqual([7, 30]);
    expect(lifetimeChoices(3)).toEqual([]);
  });
  it('turns a chosen date into days', () => {
    const today = new Date(2026, 10, 19, 15, 30);
    expect(dateIn(1, today)).toBe('2026-11-20');
    expect(dateIn(365, today)).toBe('2027-11-19');
    expect(daysUntilDate('2026-11-20', today)).toBe(1);
    expect(daysUntilDate('2026-12-19', today)).toBe(30);
    expect(daysUntilDate(dateIn(365, today), today)).toBe(365);
    // Across the end of summer time, a day is still a day.
    expect(daysUntilDate('2027-04-01', new Date(2027, 2, 1))).toBe(31);
  });
  it('rounds a key\'s lifetime up to whole days', () => {
    expect(keyLifetime({ createdAt: '2026-11-19T10:00:00.000Z', expiresAt: '2026-11-26T10:00:00.000Z' })).toBe(7);
    expect(keyLifetime({ createdAt: '2026-11-19T10:00:00.000Z', expiresAt: '2026-11-26T10:00:00.001Z' })).toBe(8);
  });
});
