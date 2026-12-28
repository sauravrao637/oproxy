// @ts-check
const { test, expect } = require('@playwright/test');
const { resetWorkspace, sampleSession } = require('./helpers');

const HOST = 'tools.example.com';

const checkout = (id, overrides) => sampleSession({
  id,
  host: HOST,
  uri: `http://${HOST}/${id}`,
  method: 'POST',
  requestHeaders: { 'content-type': 'application/json', authorization: `Bearer secret-${id}` },
  ...overrides,
});

test.describe('Working with whole sessions', () => {
  test.beforeEach(async ({ page, request }) => {
    await resetWorkspace(request);
    await removeSaved(request);
    const sessions = [
      checkout('before', { timestamp: '2026-01-01T10:00:00Z', requestBody: '{"qty":1,"sku":"A"}' }),
      checkout('after', { timestamp: '2026-01-01T10:05:00Z', requestBody: '{"qty":2,"sku":"A"}', status: 500 }),
    ];
    expect((await request.post('/admin/sessions/import', { data: { sessions, merge: false } })).ok()).toBe(true);
    await page.goto('/');
    await expect(page.locator('tbody tr')).toHaveCount(2);
  });

  test.afterEach(async ({ request }) => {
    await removeSaved(request);
    await request.delete('/admin/sessions');
  });

  async function removeSaved(request) {
    for (const { name } of await (await request.get('/admin/sessions/saved')).json()) {
      await request.delete(`/admin/sessions/saved/${encodeURIComponent(name)}`);
    }
  }

  const row = (page, text) => page.locator('tbody tr', { hasText: text });
  const clipboard = (page) => page.evaluate(() => navigator.clipboard.readText());

  test('compares two sessions, hiding secrets until asked', async ({ page }) => {
    await row(page, '/before').getByRole('checkbox').check();
    const compare = page.getByRole('button', { name: 'Compare' });
    await expect(compare).toBeDisabled();
    await row(page, '/after').getByRole('checkbox').check();
    await compare.click();

    const dialog = page.getByRole('dialog', { name: 'Compare sessions' });
    await expect(dialog.locator('.diff-sides li').first()).toContainText('/before');
    await expect(dialog).toContainText('-  "qty": 1');
    await expect(dialog).toContainText('+  "qty": 2');
    await expect(dialog).toContainText('-200');
    await expect(dialog).toContainText('+500');
    await expect(dialog).toContainText(/authorization: .* \(differs, hidden\)/);
    await expect(dialog).not.toContainText('secret-');

    await dialog.getByRole('button', { name: 'Raw' }).click();
    await page.getByRole('button', { name: 'Show raw' }).click();
    await expect(dialog).toContainText('+authorization: Bearer secret-after');

    await page.keyboard.press('Escape');
    await expect(dialog).toHaveCount(0);
  });

  test('saves, loads and deletes sessions', async ({ page, request }) => {
    await page.getByRole('button', { name: 'Saved sessions' }).click();
    const dialog = page.getByRole('dialog', { name: 'Saved sessions' });
    await dialog.getByLabel('Name for the saved file').fill('Checkout: bug/1');
    await dialog.getByRole('button', { name: 'Save 2 sessions' }).click();
    // Characters a file name cannot hold are replaced.
    await expect(dialog.locator('li')).toContainText('Checkout- bug-1');

    await request.delete('/admin/sessions');
    await page.reload();
    await expect(page.locator('tbody tr', { hasText: HOST })).toHaveCount(0);

    await page.getByRole('button', { name: 'Saved sessions' }).click();
    await expect(dialog.getByRole('button', { name: 'Save 0 sessions' })).toBeDisabled();
    await dialog.getByRole('button', { name: 'Load Checkout- bug-1' }).click();
    await expect(dialog).toHaveCount(0);
    await expect(page.locator('tbody tr', { hasText: HOST })).toHaveCount(2);

    await page.getByRole('button', { name: 'Saved sessions' }).click();
    await dialog.getByRole('button', { name: 'Load Checkout- bug-1' }).click();
    await expect(page.getByRole('alertdialog')).toContainText('replaces the 2 sessions');
    await page.getByRole('button', { name: 'Cancel' }).click();

    await dialog.getByRole('button', { name: 'Delete Checkout- bug-1' }).click();
    await page.getByRole('alertdialog').getByRole('button', { name: 'Delete' }).click();
    await expect(dialog).toContainText('Nothing saved yet');
  });

  test('asks before replacing a saved file', async ({ page, request }) => {
    const save = (path) => request.post('/admin/sessions/save', { data: { path } });
    const size = async () => (await (await request.get('/admin/sessions/saved')).json())[0].size_bytes;
    expect((await save('sessions/Kept.json')).ok()).toBe(true);
    const before = await size();
    await request.post('/admin/sessions/import', { data: { sessions: [checkout('third')], merge: true } });

    await page.getByRole('button', { name: 'Saved sessions' }).click();
    const dialog = page.getByRole('dialog', { name: 'Saved sessions' });
    await dialog.getByLabel('Name for the saved file').fill('kept');
    await dialog.getByRole('button', { name: /^Save/ }).click();
    await expect(page.getByRole('alertdialog')).toContainText('Replace the saved file');
    await page.getByRole('alertdialog').getByRole('button', { name: 'Cancel' }).click();
    expect(await size()).toBe(before);
  });

  test('files outside the saved folder are safe', async ({ request }) => {
    const save = await request.post('/admin/sessions/save', { data: { path: 'breakpoints.json' } });
    expect(save.status()).toBe(400);
    for (const name of ['../breakpoints', '../../Cargo', '/etc/hosts']) {
      const res = await request.delete(`/admin/sessions/saved/${encodeURIComponent(name)}`);
      expect(res.status()).toBe(404);
    }
  });

  test('a file that cannot be loaded leaves the sessions alone', async ({ request }) => {
    // Settings files exist but do not hold sessions.
    await request.post('/admin/breakpoints', { data: { id: 'load-test', location: { path: '/x' }, bp_type: 'Request', enabled: false } });
    for (const path of ['breakpoints.json', 'sessions/missing.json', '../Cargo.toml']) {
      const res = await request.post('/admin/sessions/load', { data: { path } });
      expect(res.ok()).toBe(false);
      expect((await res.json()).error).toBeTruthy();
    }
    const { sessions } = await (await request.get('/api/sessions')).json();
    expect(sessions).toHaveLength(2);
    for (const rule of await (await request.get('/admin/breakpoints')).json()) {
      if (rule.location?.path === '/x') await request.delete(`/admin/breakpoints/${rule.id}`);
    }
  });

  test('compares sessions that match, lack a response or hold binary data', async ({ page, request }) => {
    const binary = (id, base64) => {
      const session = checkout(id, { requestBody: base64 });
      return { ...session, request: { ...session.request, uri: `http://${HOST}/same`, headers: {}, body_encoding: 'base64' } };
    };
    const sessions = [binary('one', 'iVBOR/8A'), binary('two', 'iVBOR/8A'), { ...binary('three', 'iVBOR/8AAA=='), response: null, metrics: null }];
    await request.post('/admin/sessions/import', { data: { sessions, merge: false } });
    await page.reload();
    await expect(page.locator('tbody tr')).toHaveCount(3);

    const dialog = page.getByRole('dialog', { name: 'Compare sessions' });
    const pending = page.locator('tbody tr', { hasNotText: '200' });
    await pending.getByRole('checkbox').check();
    await page.locator('tbody tr', { hasText: '200' }).first().getByRole('checkbox').check();
    await page.getByRole('button', { name: 'Compare' }).click();
    await expect(dialog).toContainText('Binary bodies differ');
    await expect(dialog).toContainText('no response to compare');
    await page.keyboard.press('Escape');

    await pending.getByRole('checkbox').uncheck();
    await page.locator('tbody tr', { hasText: '200' }).last().getByRole('checkbox').check();
    await page.getByRole('button', { name: 'Compare' }).click();
    await expect(dialog.getByText('No differences.')).toHaveCount(2);
  });

  test('copies a request as Fetch or Python, redacted unless asked', async ({ page, context }) => {
    await context.grantPermissions(['clipboard-read', 'clipboard-write']);
    await row(page, '/before').click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Copy as Fetch' }).click();
    await expect.poll(() => clipboard(page)).toContain('fetch(');
    expect(await clipboard(page)).not.toContain('secret-before');

    await row(page, '/before').click();
    await page.getByRole('button', { name: 'Copy as Fetch or Python' }).click();
    await page.getByRole('menuitem', { name: /Raw Python/ }).click();
    await page.getByRole('alertdialog').getByRole('button', { name: 'Copy' }).click();
    await expect.poll(() => clipboard(page)).toContain('import requests');
    expect(await clipboard(page)).toContain('secret-before');
  });
});
