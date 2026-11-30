// SPDX-License-Identifier: AGPL-3.0-only
// The "isolated" checkbox, shown only on a server, and the label of an isolated app.
import { render } from 'svelte/server';
import { afterEach, describe, expect, it } from 'vitest';
import type { Session, Store } from '$lib/api/shapes';
import { session } from '$lib/session.svelte';
import IsolatedCheck from './IsolatedCheck.svelte';
import IsolatedTag from './IsolatedTag.svelte';

const as = (mode: 'server' | 'local') => session.replace({ mode } as Session);

describe('isolated apps', () => {
  afterEach(() => {
    session.value = null;
  });

  it('the checkbox is offered on a server, with its help line', () => {
    as('server');
    const off = render(IsolatedCheck, { props: { id: 'iso' } }).body;
    expect(off).toContain('type="checkbox"');
    expect(off).toContain('Run in its own container');
    expect(off).toContain('Keeps this app’s memories out of reach of your other agents even if one is broken into. Uses more of the server.');
    expect(off).not.toMatch(/checked/);
    expect(render(IsolatedCheck, { props: { id: 'iso', checked: true } }).body).toMatch(/\bchecked\b/);
  });

  it('a local install shows no checkbox', () => {
    as('local');
    expect(render(IsolatedCheck, { props: { id: 'iso', checked: true } }).body).not.toContain('checkbox');
  });

  it('an isolated app carries a small label, other apps none', () => {
    const app = (isolated: boolean) => ({ id: 'a', name: 'Agent', isolated }) as Store;
    expect(render(IsolatedTag, { props: { app: app(true) } }).body).toMatch(/<span class="tag"[^>]*>isolated<\/span>/);
    expect(render(IsolatedTag, { props: { app: app(false) } }).body).not.toContain('isolated');
  });
});
