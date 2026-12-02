// SPDX-License-Identifier: AGPL-3.0-only
// Snapshots of one store: snapshot now, the row appears, rename, keep and stop keeping, restore
// with its banner and undo, delete and undo delete, the banner and tick box of a forget, and
// the kept snapshots line of the delete-app dialog. It works on an app of its own, so the
// other files' store stays as it was. A second test answers the snapshot routes itself.
import { expect, test } from '@playwright/test';
import { api } from './support/daemon';
import { daemon, noScriptRan, open } from './support/ui';

const run = Date.now().toString(36);

interface Snap {
  id: string;
  kind: string;
}
interface List {
  items: Snap[];
}
interface Memories {
  items: { summary: string }[];
}

test('delayed forget clean-up appears once across the store’s screens', async ({ page }) => {
  const stores = (await api<{ items: { id: string; kind: string }[] }>(
    daemon(), 'GET', '/v1/stores',
  )).body.items;
  const personal = stores.find((store) => store.kind === 'personal');
  expect(personal).toBeDefined();
  await page.route(`**/v1/stores/${personal!.id}/status`, async (route) => {
    const response = await route.fetch();
    await route.fulfill({
      response,
      json: {
        ...await response.json(),
        forgetCleanup: { pending: true, removesOlderAt: null, overdue: true, reason: 'upload_budget' },
      },
    });
  });
  const banner = page.getByText('Clean-up after a forget is delayed. This server has used its upload allowance for this hour. Older snapshots still hold the forgotten memory until it finishes.');
  await open(page, '/explore');
  await expect(banner).toBeVisible();
  await page.getByRole('link', { name: 'Snapshots' }).click();
  await expect(banner).toHaveCount(1);
  await expect(banner).toBeVisible();
});

test('snapshot now, rename, keep, restore and undo, delete and undo delete, and a forget', async ({ page }) => {
  test.setTimeout(180_000);
  const d = daemon();
  const appName = `Snapshots ${run}`;
  const app = (await api<{ id: string }>(d, 'POST', '/v1/stores', { name: appName })).body.id;
  const h = { 'Knoggin-Store': app };
  const kept = (await api<{ id: string }>(d, 'POST', '/v1/memories', { summary: `Kept fact ${run}` }, h)).body.id;
  const list = async () => (await api<List>(d, 'GET', `/v1/stores/${app}/snapshots`)).body;
  const summaries = async () => (await api<Memories>(d, 'GET', '/v1/memories', undefined, h)).body.items.map((m) => m.summary);
  // The daemon saves a store a moment after a change.
  await expect.poll(async () => (await list()).items.length, { timeout: 20_000 }).toBeGreaterThan(0);

  await open(page, `/snapshots?store=${app}`);
  await expect(page.getByRole('heading', { name: 'Snapshots' })).toBeVisible();
  await expect(page.getByText('Knoggin saves a snapshot of this store a few seconds after every change.')).toBeVisible();

  // Snapshot now, with a name that holds markup: it is shown as text.
  const marked = `<img src=x onerror="window.__xss=1"> ${run}`;
  await page.getByRole('button', { name: 'Snapshot now' }).click();
  const now = page.getByRole('dialog', { name: 'Snapshot now' });
  await expect(now.getByLabel('Name')).toHaveValue(/^Manual, /);
  await now.getByLabel('Name').fill(marked);
  await now.getByLabel('Note').fill('Asked the agent to merge duplicates after this');
  await now.getByRole('button', { name: 'Snapshot now' }).click();
  await expect(now).toBeHidden();
  const first = page.getByRole('row', { name: marked });
  await expect(first).toBeVisible();
  await expect(first.getByText('Manual', { exact: true })).toBeVisible();
  await expect(first.getByText('Asked the agent to merge duplicates after this')).toBeVisible();
  await expect(page.locator('img[src="x"]')).toHaveCount(0);

  // Rename.
  const name = `Before the cleanup ${run}`;
  await first.getByRole('button', { name: `More for ${marked}` }).click();
  await page.getByRole('menuitem', { name: 'Rename…' }).click();
  const rename = page.getByRole('dialog', { name: 'Rename snapshot' });
  await rename.getByLabel('Name').fill(name);
  await rename.getByRole('button', { name: 'Save' }).click();
  const row = page.getByRole('row', { name });
  await expect(row).toBeVisible();

  // Keep, then stop keeping: inside its own time it needs no question.
  await row.getByRole('button', { name: 'Keep' }).click();
  await expect(row.getByText('Kept', { exact: true })).toBeVisible();
  await expect(row.getByText('Kept', { exact: true })).toHaveAttribute('title', /^Kept by you on /);
  await row.getByRole('button', { name: 'Stop keeping' }).click();
  await expect(row.getByRole('button', { name: 'Keep' })).toBeVisible();
  await expect(row.getByText('Latest', { exact: true })).toBeVisible();

  // A later write, saved by the daemon, then a restore to the named snapshot.
  const later = `Later fact ${run}`;
  await api(d, 'POST', '/v1/memories', { summary: later }, h);
  await expect.poll(async () => (await list()).items[0]?.kind, { timeout: 20_000 }).toBe('automatic');
  await page.reload();
  await expect(row.getByText(/^until /)).toBeVisible();
  await row.getByRole('button', { name: 'Restore' }).click();
  const restore = page.getByRole('dialog', { name: new RegExp(`^Restore ${appName} to ${name} \\(`) });
  await expect(restore.getByText('Agents using this store wait a few seconds while it restores.')).toBeVisible();
  await restore.getByRole('button', { name: 'Restore' }).click();
  const restored = page.getByText(new RegExp(`^Restored to ${name} \\(.*\\) by you\\. What was saved after that point is in the snapshot Before restore, `));
  await expect(restored).toBeVisible({ timeout: 30_000 });
  await expect(page.getByText(/^Finished /)).toBeVisible();
  await expect.poll(summaries, { timeout: 20_000 }).not.toContain(later);

  // Undo the restore: the same dialog, for the before-restore snapshot.
  await page.getByRole('button', { name: 'Undo restore' }).click();
  const undo = page.getByRole('dialog', { name: /^Restore .* to Before restore, / });
  await undo.getByRole('button', { name: 'Restore' }).click();
  await expect(page.getByText(/^Restored to Before restore, .* by you\./)).toBeVisible({ timeout: 30_000 });
  await expect.poll(summaries, { timeout: 20_000 }).toContain(later);

  // Delete, then undo the delete.
  await row.getByRole('button', { name: `More for ${name}` }).click();
  await page.getByRole('menuitem', { name: 'Delete…' }).click();
  const del = page.getByRole('alertdialog', { name: `Delete ${name}?` });
  await expect(del.getByText(/^It is removed on .*\. You can undo this until then\./)).toBeVisible();
  await del.getByRole('button', { name: 'Delete' }).click();
  await expect(row.getByText(/^removed /)).toBeVisible();
  await row.getByRole('button', { name: `More for ${name}` }).click();
  await page.getByRole('menuitem', { name: 'Undo delete' }).click();
  await expect(row.getByText(/^until /)).toBeVisible();

  // A forget: the banner, and restoring from before it needs the tick box.
  await api(d, 'DELETE', `/v1/memories/${kept}`, undefined, h);
  await expect.poll(async () => (await api<{ pendingForget: unknown }>(d, 'GET', `/v1/stores/${app}/snapshots`)).body.pendingForget, { timeout: 20_000 }).not.toBeNull();
  await page.reload();
  await expect(page.getByText(/^A memory was forgotten (on .*|recently)\. Snapshots from before then are removed on .*, kept ones too\./)).toBeVisible();
  await row.getByRole('button', { name: 'Restore' }).click();
  const over = page.getByRole('dialog', { name: new RegExp(`^Restore ${appName} to ${name}`) });
  const tick = over.getByRole('checkbox', { name: /^This brings back memories that were forgotten/ });
  await expect(tick).not.toBeChecked();
  await expect(over.getByRole('button', { name: 'Restore' })).toBeDisabled();
  await tick.check();
  await expect(over.getByRole('button', { name: 'Restore' })).toBeEnabled();
  await over.getByRole('button', { name: 'Cancel' }).click();

  // A kept snapshot goes with the app: the delete dialog says so.
  await row.getByRole('button', { name: 'Keep' }).click();
  await expect(row.getByText('Kept', { exact: true })).toBeVisible();
  await page.goto(page.url().replace(/\/snapshots.*$/, `/apps/${app}`));
  await page.getByRole('button', { name: 'More actions' }).click();
  await page.getByRole('menuitem', { name: 'Delete app…' }).click();
  const gone = page.getByRole('alertdialog', { name: `Delete ${appName}?` });
  await expect(gone.getByText(/^This also removes 1 kept snapshot when (the day is|the \d+ days are) over\.$/)).toBeVisible();
  await gone.getByRole('button', { name: 'Keep app' }).click();
  await noScriptRan(page);
});

const A = '0b5a7c1e-3f2d-4e6a-9b8c-1d2e3f4a5b6c';
const B = '7d1f2e3a-4b5c-4d6e-8f70-8192a3b4c5d6';
const HOUR = '2026-11-30T14:00:00.000Z';
const snap = (store: string, id: string, name: string, over: Record<string, unknown> = {}) => ({
  id,
  storeId: store,
  name,
  nameIsDefault: false,
  note: null,
  kind: 'automatic',
  takenAt: '2026-11-30T14:30:00Z',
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
  staysUntil: null,
  removeBecause: null,
  holdsForgotten: false,
  retainedBecause: ['last_hour'],
  storage: { kind: 'full', sizeBytes: 2048, basedOn: null },
  ...over,
});
const listOf = (store: string) => ({
  items: [
    snap(store, '0000000001-0000000050', `Latest of ${store}`, { stays: 'latest', retainedBecause: ['newest'] }),
    snap(store, '0000000001-0000000040', `Kept of ${store}`, { kept: true, canReleaseKeep: true, keptBy: { kind: 'local', name: null }, keptAt: '2026-11-30T14:31:00Z', stays: 'kept', releaseRemoves: true }),
  ],
  folded: [{ hour: HOUR, count: 1 }],
  pendingForget: null,
  restore: null,
  limits: { manual: 0, manualMax: 20, kept: 1, keptMax: 10 },
});

for (const { status, code } of [{ status: 404, code: 'not_found' }, { status: 500, code: 'internal' }]) {
  test(`a snapshot link returning ${status} keeps the selected app and lets the reader retry`, async ({ page }) => {
    const name = `Selected app ${status} ${run}`;
    const selected = (await api<{ id: string }>(daemon(), 'POST', '/v1/stores', { name })).body.id;
    await page.route('**/v1/stores', async (route) => {
      const response = await route.fetch();
      const body = await response.json();
      const items = body.items.map((item: { id: string }) => item.id === selected ? { ...item, shared: true } : item);
      await route.fulfill({ response, json: { ...body, items } });
    });
    let available = false;
    await page.route(`**/v1/stores/${A}/snapshots`, (route) => available
      ? route.fulfill({ json: listOf(A) })
      : route.fulfill({ status, json: { error: { code } } }));

    const origin = await open(page);
    await page.getByRole('button', { name: /Switch store$/ }).click();
    const option = page.getByRole('menuitemradio', { name: new RegExp(name) });
    await expect(option).toContainText('Owner');
    await option.click();
    const switcher = page.getByRole('button', { name: `App: ${name}. Switch store` });
    await expect(switcher).toBeVisible();

    const link = `${origin}/snapshots?store=${A.toUpperCase()}&view=recent#points`;
    await page.goto(link);
    const retry = page.getByRole('button', { name: 'Retry', exact: true });
    await expect(retry).toBeVisible();
    await expect(page).toHaveURL(link);
    await expect(switcher).toBeVisible();
    await expect(page.getByText(/You no longer have access/)).toHaveCount(0);

    available = true;
    await retry.click();
    await expect(page.getByRole('row', { name: `Latest of ${A}` })).toBeVisible();
    await expect(page).toHaveURL(link);
    await expect(switcher).toBeVisible();
  });
}

test('a crafted store link builds no request, folds belong to their store, and stopping a keep asks when it removes', async ({ page }) => {
  const asked: string[] = [];
  page.on('request', (r) => asked.push(new URL(r.url()).pathname));
  await page.route(/\/v1\/stores\/[^/]+\/snapshots(\?.*)?$/, (r) => {
    const url = new URL(r.request().url());
    const store = url.pathname.split('/')[3];
    if (url.searchParams.get('hour'))
      return r.fulfill({ json: { ...listOf(store), items: [snap(store, '0000000001-0000000042', `Folded of ${store}`, { takenAt: '2026-11-30T14:10:00Z', retainedBecause: ['chain'] })], folded: [] } });
    return r.fulfill({ json: listOf(store) });
  });

  await open(page, '/snapshots?store=..%2Fadmin');
  await expect(page.getByText('No store with this ID.')).toBeVisible();
  await expect(page.getByRole('button', { name: 'Snapshot now' })).toHaveCount(0);
  expect(asked.filter((p) => p.startsWith('/v1/') && /\/snapshots|\/restore/.test(p))).toEqual([]);

  await page.goto(page.url().replace(/\/snapshots.*$/, `/snapshots?store=${A}`));
  const fold = page.getByRole('button', { name: '1 more point this hour' });
  await fold.click();
  await expect(page.getByRole('row', { name: `Folded of ${A}` })).toBeVisible();

  // Another store, without leaving the page: its fold is closed and A's points are gone.
  await page.evaluate((b) => {
    const a = document.createElement('a');
    a.href = `/snapshots?store=${b}`;
    a.textContent = 'to B';
    document.body.append(a);
  }, B);
  await page.getByRole('link', { name: 'to B' }).click();
  await expect(page.getByRole('row', { name: `Latest of ${B}` })).toBeVisible();
  await expect(page.getByRole('row', { name: `Folded of ${A}` })).toHaveCount(0);
  await expect(fold).toHaveAttribute('aria-expanded', 'false');

  // Nothing else holds the kept one once it is released: the question comes first.
  await page.getByRole('row', { name: `Kept of ${B}` }).getByRole('button', { name: 'Stop keeping' }).click();
  const ask = page.getByRole('alertdialog', { name: 'Stop keeping it?' });
  await expect(ask.getByText(/^Nothing else holds this snapshot\. It will be removed on /)).toBeVisible();
  await ask.getByRole('button', { name: 'Cancel' }).click();
  expect(asked.filter((p) => p.includes('/v1/stores/') && !p.startsWith(`/v1/stores/${A}`) && !p.startsWith(`/v1/stores/${B}`) && /\/snapshots|\/restore/.test(p))).toEqual([]);
});

test('a set-only hold shows its name and leaves the independent Keep action', async ({ page }) => {
  await page.route(`**/v1/stores/${A}/snapshots`, (route) => route.fulfill({ json: {
    ...listOf(A),
    items: [snap(A, '0000000001-0000000050', 'Snapshot held by a set', {
      kept: true, keptBy: { kind: 'set', name: 'Project archive' }, stays: 'latest',
    })],
    folded: [],
  } }));
  await open(page, `/snapshots?store=${A}`);
  const row = page.getByRole('row', { name: 'Snapshot held by a set' });
  await expect(row.getByText('Kept', { exact: true })).toHaveAttribute('title', 'Kept as part of Project archive');
  await expect(row.getByRole('button', { name: 'Stop keeping' })).toHaveCount(0);
  await expect(row.getByRole('button', { name: 'Keep', exact: true })).toBeVisible();
});

test('scope restore previews a set and requires the exact confirmation', async ({ page }) => {
  test.setTimeout(120_000);
  const d = daemon();
  const appName = `Scope notes ${run}`;
  const app = (await api<{ id: string }>(d, 'POST', '/v1/stores', { name: appName })).body.id;
  const headers = { 'Knoggin-Store': app };
  await api(d, 'POST', '/v1/memories', { summary: `Before the set ${run}` }, headers);
  const newest = async () => (await api<List>(d, 'GET', `/v1/stores/${app}/snapshots`)).body.items[0]?.id;
  await expect.poll(newest, { timeout: 20_000 }).toBeTruthy();
  const before = await newest();
  const after = `After the set ${run}`;

  await open(page, `/snapshots?store=${app}`);
  const scope = page.getByRole('group', { name: 'Snapshot scope' });
  await expect(scope.getByRole('button', { name: 'Whole server' })).toHaveCount(0);
  await scope.getByRole('button', { name: 'All my stores' }).click();
  const stores = page.getByRole('region', { name: 'Stores' });
  await expect(stores.getByRole('link', { name: appName })).toHaveAttribute('href', `/snapshots?store=${app}`);
  await page.getByRole('button', { name: 'Snapshot now' }).click();
  const take = page.getByRole('dialog', { name: 'Snapshot now' });
  const setName = `Before the changes ${run}`;
  await take.getByLabel('Name').fill(setName);
  await take.getByRole('button', { name: 'Snapshot now' }).click();
  await expect(take).toBeHidden();
  const sets = page.getByRole('region', { name: 'Snapshots of all stores' });
  await expect(sets.getByText(setName)).toBeVisible();
  await expect(sets.getByText('Taking snapshots…')).toHaveCount(0);

  await api(d, 'POST', '/v1/memories', { summary: after }, headers);
  await expect.poll(newest, { timeout: 20_000 }).not.toBe(before);
  await page.getByRole('button', { name: 'Restore to a time…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Restore to a time' });
  const date = dialog.getByRole('textbox', { name: 'Date and time', exact: true });
  await expect(date).toHaveAttribute('min', /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/);
  await expect(date).toHaveAttribute('max', /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/);
  await expect(dialog.getByRole('button', { name: 'Preview' })).toBeDisabled();
  await dialog.getByLabel('Snapshot set').selectOption({ label: setName });
  await dialog.getByRole('button', { name: 'Preview' }).click();
  const preview = dialog.getByRole('table', { name: 'Restore preview' });
  await expect(preview.getByRole('row', { name: new RegExp(appName) })).toBeVisible();
  await dialog.getByRole('button', { name: 'Continue' }).click();

  const confirmation = dialog.getByRole('textbox', { name: 'Type restore to confirm' });
  const apply = dialog.getByRole('button', { name: 'Restore 1 store', exact: true });
  await expect(apply).toBeDisabled();
  await confirmation.fill('Restore');
  await expect(apply).toBeDisabled();
  await confirmation.fill('restore ');
  await expect(apply).toBeDisabled();
  await confirmation.fill('restore');
  await expect(apply).toBeEnabled();
  await apply.click();
  await expect(dialog).toBeHidden();
  const results = page.getByRole('region', { name: 'Restores' });
  await expect(results.getByText(/1 restored · 0 waiting .* 0 failed/).last()).toBeVisible({ timeout: 25_000 });
  const summaries = async () => (await api<Memories>(d, 'GET', '/v1/memories', undefined, headers)).body.items.map((m) => m.summary);
  await expect.poll(summaries).not.toContain(after);
  await results.getByRole('button', { name: 'Undo restore' }).click();
  await page.getByRole('alertdialog', { name: 'Undo restore?' }).getByRole('button', { name: 'Undo restore' }).click();
  await expect.poll(summaries, { timeout: 25_000 }).toContain(after);
});

test('the server scope waits for its preview and requires the exact host name', async ({ page }) => {
  const hostname = 'knoggin.example.test';
  const user = 'c62175f3-d4b7-43e4-a978-4e7d563107a2';
  const set = 'a60810f5-36be-418c-9e4f-c6b6c97a4e4f';
  const preview = '688de89e-c15d-4c0a-83cd-f5c54f2ad58d';
  const execution = '06563a6b-169f-4078-b017-9780b7095640';
  const takenAt = new Date().toISOString();
  const totals = { stores: 1, restored: 0, waiting: 0, ready: 1, unchanged: 0, skipped: 0, skippedByReason: {}, failed: 0 };
  const job = {
    id: preview, scope: { kind: 'server', id: null }, target: { set }, dryRun: true, state: 'done',
    reason: null, requestedBy: { kind: 'server_admin', name: null }, requestedAt: takenAt, finishedAt: takenAt,
    undoes: null, preview: null, bringsBackForgotten: false, totals,
    stores: [{ storeId: A, name: 'Shared notes', state: 'ready', reason: null, bringsBackForgotten: false, snapshot: { id: '0000000001-0000000001', takenAt } }],
    nextCursor: null,
  };
  const sets = [{ id: set, scope: job.scope, name: 'Before cleanup', nameIsDefault: false, note: null,
    takenAt, createdBy: job.requestedBy, kept: true, state: 'done', stores: 1, failed: 0, failedStores: [], failureVersion: 'initial', nextFailureCursor: null, pendingKeep: null, staysUntil: null }];
  let applied: unknown;
  await page.route('**/v1/session', async (route) => {
    const response = await route.fetch();
    const original = await response.json();
    await route.fulfill({ response, json: {
      ...original, mode: 'server', signedIn: true, publicUrl: `https://${hostname}:8443`,
      user: { ...original.user, id: user, isAdmin: true },
    } });
  });
  await page.route(`**/v1/users/${user}/snapshots`, (route) => route.fulfill({ json: {
    items: [], restores: [], stores: [{ storeId: A, name: 'Shared notes', shared: true, deleted: false, latest: null, snapshots: 0, kept: 0 }],
  } }));
  await page.route('**/v1/users', (route) => route.fulfill({ json: { items: [], nextCursor: null } }));
  await page.route('**/v1/admin/snapshots', (route) => route.fulfill({ json: { items: sets, restores: [], stores: [] } }));
  await page.route('**/v1/admin/restores', async (route) => {
    const body = route.request().postDataJSON();
    if (body.dryRun) {
      await route.fulfill({ status: 202, json: { ...job, state: 'running', stores: [] } });
    } else {
      applied = body;
      await route.fulfill({ status: 202, json: { ...job, id: execution, dryRun: false, preview } });
    }
  });
  await page.route(`**/v1/admin/restores/${preview}`, (route) => route.fulfill({ json: job }));
  await page.route(`**/v1/admin/restores/${execution}`, (route) => route.fulfill({ json: { ...job, id: execution, dryRun: false, preview } }));

  await open(page, `/snapshots?user=${user}`);
  const shared = page.getByRole('region', { name: 'Stores' });
  await expect(shared.getByRole('link', { name: 'Shared notes' })).toHaveAttribute('href', `/snapshots?store=${A}`);
  await expect(shared.getByText('Restore from the app’s own screen')).toBeVisible();
  await page.getByRole('button', { name: 'Whole server' }).click();
  await page.getByRole('button', { name: 'Restore to a time…' }).click();
  const dialog = page.getByRole('dialog', { name: 'Restore to a time' });
  await dialog.getByLabel('Snapshot set').selectOption({ label: 'Before cleanup' });
  await dialog.getByRole('button', { name: 'Preview' }).click();
  await expect(dialog.getByRole('table').getByText('Shared notes')).toBeVisible();
  await dialog.getByRole('button', { name: 'Continue' }).click();
  const typed = dialog.getByRole('textbox', { name: `Type ${hostname} to confirm` });
  const submit = dialog.getByRole('button', { name: 'Restore 1 store', exact: true });
  await typed.fill('restore');
  await expect(submit).toBeDisabled();
  await typed.fill(`${hostname}:8443`);
  await expect(submit).toBeDisabled();
  await typed.fill(hostname);
  await expect(submit).toBeEnabled();
  await submit.click();
  await expect(dialog).toBeHidden();
  expect(applied).toEqual({ set, preview });
});

test('failed store pages restart when another Keep changes the outcome', async ({ page }) => {
  const id = 'a60810f5-36be-418c-9e4f-c6b6c97a4e4f';
  const first = { storeId: A, name: 'Failed first', reason: 'quota' };
  const second = { storeId: 'c62175f3-d4b7-43e4-a978-4e7d563107a2', name: 'Failed second', reason: 'quota' };
  const replaced = { storeId: A, name: 'Failed in the new Keep', reason: 'snapshot_limit' };
  const set = {
    id, scope: { kind: 'user', id: A }, name: 'Before cleanup', nameIsDefault: false, note: null,
    takenAt: new Date().toISOString(), createdBy: { kind: 'local', name: null }, kept: false,
    state: 'done', stores: 1, failed: 3, failedStores: [first], failureVersion: 'first', nextFailureCursor: 'first-page',
    pendingKeep: null, staysUntil: null,
  };
  let changed = false;
  await page.route('**/v1/account/snapshots', (route) => route.fulfill({
    json: {
      items: [changed ? { ...set, failed: 1, failedStores: [replaced], failureVersion: 'second', nextFailureCursor: null } : set],
      restores: [],
      stores: [],
    },
  }));
  await page.route(`**/v1/account/snapshots/${id}?failureCursor=*`, async (route) => {
    if (new URL(route.request().url()).searchParams.get('failureCursor') === 'first-page') {
      await route.fulfill({ json: { ...set, failedStores: [second], nextFailureCursor: 'second-page' } });
    } else {
      changed = true;
      await route.fulfill({ status: 409, json: { error: { code: 'conflict', reason: 'set_failures_changed', message: 'The failed stores changed. Load the snapshot set again.' } } });
    }
  });
  await open(page, '/snapshots?scope=account');
  const names = page.getByRole('list', { name: 'Stores that failed' });
  const more = page.getByRole('button', { name: 'More failed stores' });
  await expect(names.getByRole('link', { name: first.name })).toBeVisible();
  await more.click();
  await expect(names.getByRole('link', { name: second.name })).toBeVisible();
  await more.click();
  await expect(names.getByRole('link', { name: replaced.name })).toBeVisible();
  await expect(page.getByText('1 failed', { exact: true })).toBeVisible();
  await expect(names.getByRole('link')).toHaveCount(1);
  await expect(more).toHaveCount(0);
});
