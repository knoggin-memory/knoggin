// SPDX-License-Identifier: AGPL-3.0-only
// A daemon without its TCP listener for agents, as a default install runs: the web UI still
// opens with knoggin open, and the pages that tell an agent how to connect give the local
// command and say that no address is needed. This file runs its own daemon.
import { expect, test } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { api, cleanup, makeHome, openUrl, start, type DaemonInfo } from './support/daemon';

test.describe.configure({ mode: 'serial' });

let d: DaemonInfo;

test.beforeAll(async () => {
  d = { bin: process.env.KNOGGIN_BIN!, home: makeHome(), extra: { KNOGGIN_SERVER__BIND: undefined } };
  try {
    await start(d);
  } catch (e) {
    cleanup(d);
    throw e;
  }
});

test.afterAll(() => cleanup(d));

test('without a TCP listener the UI opens and agents need no address', async ({ page }) => {
  expect(JSON.parse(readFileSync(join(d.home, 'run', 'daemon.lock'), 'utf8')).address).toBeNull();
  const session = await api<{ publicUrl: string | null; mcpUrl: string | null }>(d, 'GET', '/v1/session');
  expect(session.body.publicUrl).toBeNull();
  expect(session.body.mcpUrl).toBeNull();
  const app = await api<{ id: string }>(d, 'POST', '/v1/stores', { name: 'No listener' });

  const url = new URL(openUrl(d));
  await page.goto(url.toString());
  await expect(page.getByText(/^daemon connected$/)).toBeVisible();
  await expect(page).not.toHaveURL(/[?&]t=/);

  await page.goto(new URL('/setup', url.origin).toString());
  await expect(page.getByRole('heading', { name: 'Set up an agent' })).toBeVisible();
  await expect(page.getByText('Local command', { exact: true })).toBeVisible();
  await expect(page.locator('code', { hasText: 'claude mcp add --scope user knoggin -- knoggin mcp' })).toBeVisible();
  await expect(page.locator('code', { hasText: /null|http:/ })).toHaveCount(0);

  await page.goto(new URL(`/apps/${app.body.id}`, url.origin).toString());
  const connect = page.getByRole('region', { name: 'Connect an agent' });
  await expect(connect.getByText('On this machine no address is needed.', { exact: false })).toBeVisible();
  await expect(connect.locator('code')).toHaveText('KNOGGIN_API_KEY=<key>');

  await page.goto(new URL('/account', url.origin).toString());
  await expect(page.getByRole('main')).toBeVisible();
  await expect(page.getByText(/null/)).toHaveCount(0);
});
