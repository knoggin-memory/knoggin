// SPDX-License-Identifier: AGPL-3.0-only
// Snapshots of one store: snapshot now, the row appears, rename, keep and stop keeping, restore
// with its banner and undo, delete and undo delete, and the banner and tick box of a forget.
// It works on an app of its own, so the other files' store stays as it was.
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
  await noScriptRan(page);
});
