// SPDX-License-Identifier: AGPL-3.0-only
import { expect, test, type Browser, type Page } from '@playwright/test';

const base = process.env.KNOGGIN_SHARING_URL;

async function signedIn(browser: Browser, cookie: string | undefined) {
  if (!base || !cookie) throw new Error('The one-host harness must supply the server address and both test sessions.');
  const context = await browser.newContext({ baseURL: base });
  await context.addCookies([{ name: 'knoggin_session', value: cookie, url: base }]);
  return context.newPage();
}

async function add(page: Page, role: 'Viewer' | 'Editor' | 'App admin') {
  const dialog = page.getByRole('dialog', { name: 'Add people' });
  await expect(dialog.getByLabel('Email')).toBeFocused();
  await dialog.getByLabel('Email').fill('bo@test.example');
  await dialog.getByLabel('Role').selectOption({ label: role });
  await dialog.getByRole('button', { name: 'Add person' }).click();
  await expect(dialog).toBeHidden();
}

async function chooseApp(page: Page, app: string) {
  await page.getByRole('button', { name: /Switch store/ }).click();
  await page.getByRole('menuitemradio', { name: new RegExp(app) }).click();
}

test('two people share an app, manage access and hand it over', async ({ browser, request }) => {
  const ana = await signedIn(browser, process.env.KNOGGIN_SHARING_OWNER);
  const bo = await signedIn(browser, process.env.KNOGGIN_SHARING_MEMBER);
  const name = 'Shared project';
  const summary = 'The team’s first shared memory';
  await ana.setViewportSize({ width: 390, height: 844 });
  await ana.goto('/apps');
  await ana.getByRole('button', { name: 'New app' }).first().click();
  await ana.getByRole('dialog', { name: 'New app' }).getByLabel('Name').fill(name);
  await ana.getByRole('button', { name: 'Create app' }).click();
  await expect(ana).toHaveURL(/\/apps\/[a-f0-9-]+$/);
  const path = new URL(ana.url()).pathname;
  const id = path.split('/').at(-1)!;

  const share = ana.getByRole('button', { name: 'Share this app' });
  await expect(share).toBeEnabled();
  await share.focus();
  await ana.keyboard.press('Enter');
  const confirmation = ana.getByRole('dialog', { name: 'Share this app?' });
  await expect(confirmation.getByText(/This app will run separately from your other apps/)).toBeVisible();
  await ana.keyboard.press('Escape');
  await expect(confirmation).toBeHidden();
  await expect(share).toBeFocused();
  await ana.keyboard.press('Enter');
  await confirmation.getByRole('button', { name: 'Share app' }).click();
  await add(ana, 'App admin');
  await expect(ana.getByRole('checkbox', { name: /Run in its own container/ })).toBeDisabled();
  await expect(ana.getByText('Shared with 2 people')).toBeVisible();
  await ana.getByRole('link', { name: 'Members' }).click();
  await expect(ana.getByRole('row', { name: /bo@test\.example/ })).toContainText('App admin');
  await expect(ana.getByRole('heading', { name: 'Changes to this app' })).toBeVisible();
  const widths = await ana.evaluate(() => ({
    page: document.documentElement.scrollWidth,
    shell: document.querySelector('.shell')!.scrollWidth,
  }));
  expect(widths.page).toBeLessThanOrEqual(390);
  expect(widths.shell).toBeLessThanOrEqual(390);
  await ana.setViewportSize({ width: 1440, height: 900 });

  await bo.goto('/apps');
  const appRow = bo.getByRole('row', { name: new RegExp(name) });
  await expect(appRow.getByText(/Added by ana on /i)).toBeVisible();
  await chooseApp(bo, name);
  await bo.goto('/keys');
  await bo.getByRole('button', { name: 'New key' }).first().click();
  const create = bo.getByRole('dialog', { name: `New key for ${name}` });
  await create.getByLabel('Name').fill('laptop-agent');
  const snapshots = create.getByRole('checkbox', { name: /Can manage snapshots/ });
  await expect(snapshots).not.toBeChecked();
  await snapshots.check();
  const write = create.getByRole('checkbox', { name: /^Write/ });
  await write.uncheck();
  await expect(snapshots).toBeDisabled();
  await expect(snapshots).not.toBeChecked();
  await write.check();
  await snapshots.check();
  await create.getByRole('button', { name: 'Create key' }).click();
  const reveal = bo.getByRole('dialog', { name: 'Key created: laptop-agent' });
  const secret = (await reveal.locator('code').textContent()) ?? '';
  expect(secret).toMatch(/^knoggin_live_/);
  await reveal.getByRole('button', { name: 'Done' }).click();
  const keyRow = bo.getByRole('row', { name: /laptop-agent/ });
  await expect(keyRow.getByText('Manage snapshots')).toBeVisible();
  await expect(keyRow.getByText('bo', { exact: true })).toBeVisible();
  const keyMemories = () => request.get(new URL('/v1/memories', bo.url()).href, {
    headers: { Authorization: `Bearer ${secret}` },
  });

  const saved = await ana.request.post('/v1/memories', {
    headers: { 'X-Knoggin-UI': '1', 'Knoggin-Store': id },
    data: { summary },
  });
  expect(saved.ok(), await saved.text()).toBeTruthy();
  const snapshotCount = async () => {
    const response = await ana.request.get(`/v1/stores/${id}/snapshots`);
    return response.ok() ? (await response.json()).items.length : 0;
  };
  await expect.poll(snapshotCount, { timeout: 25_000 }).toBeGreaterThan(0);
  const mark = await ana.request.post(`/v1/stores/${id}/snapshots`, {
    headers: { 'X-Knoggin-UI': '1' },
    data: { name: 'Before the second memory' },
  });
  expect(mark.ok(), await mark.text()).toBeTruthy();
  const second = await bo.request.post('/v1/memories', {
    headers: { 'X-Knoggin-UI': '1', 'Knoggin-Store': id },
    data: { summary: 'Bo added a second shared memory' },
  });
  expect(second.ok(), await second.text()).toBeTruthy();
  await expect.poll(snapshotCount, { timeout: 25_000 }).toBeGreaterThan(1);
  await ana.goto(`/snapshots?store=${id}`);
  await ana.getByRole('row', { name: /Before the second memory/ }).getByRole('button', { name: 'Restore', exact: true }).click();
  const restore = ana.getByRole('dialog', { name: /^Restore / });
  await expect(restore.getByText('This changes the app for everyone in it (2 people).')).toBeVisible();
  await ana.keyboard.press('Escape');

  const deepLink = `/snapshots?store=${id}&view=recent#points`;
  await bo.goto(deepLink);
  await bo.getByRole('row', { name: /Before the second memory/ }).getByRole('button', { name: 'Restore', exact: true }).click();
  const boRestore = bo.getByRole('dialog', { name: /^Restore / });
  await expect(boRestore.getByRole('button', { name: 'Restore', exact: true })).toBeEnabled();
  const boMembers = await bo.context().newPage();
  await boMembers.goto(`${path}/members`);
  await boMembers.getByRole('button', { name: 'Add people' }).click();
  const boAdd = boMembers.getByRole('dialog', { name: 'Add people' });
  await boAdd.getByLabel('Email').fill('another@test.example');
  await expect(boAdd.getByRole('button', { name: 'Add person' })).toBeEnabled();

  await ana.goto(`${path}/members`);
  await ana.getByRole('button', { name: 'Change role for bo' }).click();
  const change = ana.getByRole('dialog', { name: 'Change role for bo' });
  await change.getByLabel('Role').selectOption({ label: 'Viewer' });
  await change.getByRole('button', { name: 'Save role' }).click();
  await expect(ana.getByRole('row', { name: /bo@test\.example/ })).toContainText('Viewer');
  await expect(ana.getByText('Changed a member’s role')).toBeVisible();

  await bo.bringToFront();
  await expect(boRestore).toBeHidden();
  await expect(bo).toHaveURL((url) => url.pathname + url.search + url.hash === deepLink);
  await expect(bo.getByText('Only the owner or an app admin can keep or restore snapshots.')).toBeVisible();
  await expect(bo.getByRole('button', { name: 'Snapshot now' })).toHaveCount(0);
  await expect(bo.getByRole('button', { name: 'Restore', exact: true })).toHaveCount(0);
  await boMembers.bringToFront();
  await expect(boMembers.getByRole('heading', { name: 'Changes to this app' })).toHaveCount(0);
  await expect(boAdd).toBeHidden();
  await expect(boMembers.getByRole('button', { name: 'Leave', exact: true })).toBeVisible();
  await boMembers.close();

  await bo.goto('/keys');
  await expect(keyRow.getByText(/Made by someone who can no longer manage/)).toBeVisible();
  await expect(bo.getByRole('button', { name: 'New key' })).toHaveCount(0);
  await expect(bo.getByRole('button', { name: 'Rotate laptop-agent' })).toHaveCount(0);
  await bo.goto('/explore');
  await bo.getByRole('button', { name: summary }).click();
  await expect(bo.getByText('Saved by')).toBeVisible();
  await expect(bo.getByText('ana', { exact: true })).toBeVisible();
  await expect(bo.getByRole('button', { name: 'Reinforce' })).toHaveCount(0);
  await expect(bo.getByRole('button', { name: 'More actions' })).toHaveCount(0);
  await bo.goto('/snapshots');
  await expect(bo.getByText('Only the owner or an app admin can keep or restore snapshots.')).toBeVisible();
  await expect(bo.getByRole('button', { name: 'Snapshot now' })).toHaveCount(0);
  await expect(bo.getByRole('button', { name: 'Restore', exact: true })).toHaveCount(0);
  await bo.goto('/explore');
  await expect(bo.getByRole('button', { name: summary })).toBeVisible();
  await bo.goto(deepLink);
  await expect(bo.getByRole('row', { name: /Before the second memory/ })).toBeVisible();
  const beforeRemoval = await bo.evaluate(() => history.length);
  const personal = (await (await bo.request.get('/v1/session')).json()).personalStoreId;
  expect(personal).toMatch(/^[a-f0-9-]+$/);
  let readPersonalSnapshots = false;
  bo.on('response', (response) => {
    if (response.ok() && new URL(response.url()).pathname === `/v1/stores/${personal}/snapshots`) {
      readPersonalSnapshots = true;
    }
  });
  const authenticated = await keyMemories();
  expect(authenticated.status()).toBe(200);
  expect((await authenticated.json()).items).toEqual(expect.arrayContaining([expect.objectContaining({ summary })]));

  await ana.getByRole('button', { name: 'Remove bo' }).click();
  const remove = ana.getByRole('alertdialog', { name: `Remove bo from ${name}?` });
  await expect(remove.getByText('laptop-agent')).toBeVisible();
  await expect(remove.getByRole('checkbox', { name: /Revoke these keys too/ })).toBeChecked();
  await remove.getByRole('button', { name: 'Remove person' }).click();
  await expect(ana.getByRole('row', { name: /bo@test\.example/ })).toHaveCount(0);
  expect((await bo.request.get(`/v1/stores/${id}`)).status()).toBe(404);
  expect((await keyMemories()).status()).toBe(401);
  await bo.bringToFront();
  await expect(bo).toHaveURL(/\/snapshots\?view=recent#points$/);
  expect(await bo.evaluate(() => history.length)).toBe(beforeRemoval);
  await expect(bo.getByRole('button', { name: /Personal.*Switch store/i })).toBeVisible();
  await expect(bo.locator('header').getByText('Personal store', { exact: true })).toBeVisible();
  await expect(bo.getByRole('group', { name: 'Snapshot scope' })
    .getByRole('button', { name: 'Personal store', exact: true, pressed: true })).toBeVisible();
  await expect.poll(() => readPersonalSnapshots).toBe(true);
  await expect(bo.getByRole('row', { name: /Before the second memory/ })).toHaveCount(0);
  await bo.getByRole('link', { name: 'Health', exact: true }).click();
  await expect(bo.getByText(`You no longer have access to ${name}.`)).toBeVisible();
  await expect(bo.getByRole('button', { name: /Personal.*Switch store/i })).toBeVisible();

  await ana.getByRole('button', { name: 'Add people' }).click();
  await add(ana, 'App admin');
  await ana.getByRole('button', { name: 'Hand over ownership' }).click();
  const hand = ana.getByRole('dialog', { name: 'Hand over ownership' });
  await hand.getByLabel('App admin').selectOption({ label: 'bo' });
  await expect(hand.getByRole('button', { name: 'Hand over' })).toBeDisabled();
  await hand.getByLabel(/Type the app’s name/).fill(name);
  await hand.getByRole('button', { name: 'Hand over' }).click();
  await expect(ana.getByRole('row', { name: /bo@test\.example/ })).toContainText('Owner');

  await ana.getByRole('button', { name: 'Leave', exact: true }).click();
  await ana.getByRole('alertdialog', { name: `Leave ${name}?` }).getByRole('button', { name: 'Leave app' }).click();
  await expect(ana).toHaveURL(/\/apps$/);
  await expect(ana.getByRole('link', { name })).toHaveCount(0);

  await bo.goto(path);
  await bo.getByRole('button', { name: 'More actions' }).click();
  await bo.getByRole('menuitem', { name: 'Delete app…' }).click();
  const deleteApp = bo.getByRole('alertdialog', { name: `Delete ${name}?` });
  await expect(deleteApp.getByText(/stops access for 1 person and turns off 0 keys/)).toBeVisible();
  await expect(deleteApp.getByRole('button', { name: 'Delete app' })).toBeDisabled();
  await deleteApp.getByLabel(/Type the app’s name/).fill(name);
  await deleteApp.getByRole('button', { name: 'Delete app' }).click();
  await expect(bo.getByText(/Deleted by bo, erased on /i)).toBeVisible();
  await expect(bo.getByRole('button', { name: 'Undo delete' })).toBeVisible();
});
