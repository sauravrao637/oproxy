// @ts-check
// Buttons whose effect no other test looks at.
const { test, expect } = require('@playwright/test');
const { gotoRail, importSession, resetWorkspace, sampleSession, withServer } = require('./helpers');

const button = (within, name) => within.getByRole('button', { name, exact: true });
const rows = page => page.locator('.list-panel tbody tr');

test.describe('Buttons', () => {
  const created = [];
  const add = async (request, path, data) => {
    const reply = await request.post(path, { data: { id: '', name: 'pushed', enabled: true, ...data } });
    expect(reply.ok()).toBeTruthy();
    const { id } = await reply.json();
    created.push(`${path}/${id}`);
    return id;
  };
  // Other tests may leave filters behind.
  test.beforeEach(({ request }) => resetWorkspace(request));
  test.afterEach(async ({ request }) => {
    for (const path of created.splice(0)) await request.delete(path);
    await request.delete('/admin/sessions');
    await resetWorkspace(request);
  });

  test('narrow the session list and widen it again', async ({ page, request }) => {
    await request.delete('/admin/sessions');
    await importSession(request, sampleSession({ id: 'a', host: 'a.test', status: 200 }), true);
    await importSession(request, sampleSession({ id: 'b', host: 'b.test', status: 503 }), true);
    await page.goto('/');
    await expect(rows(page)).toHaveCount(2);
    for (const status of ['2xx', '5xx']) {
      const chip = button(page, status);
      const pressed = await chip.getAttribute('aria-pressed');
      await chip.click();
      await expect(chip).not.toHaveAttribute('aria-pressed', pressed || '');
      await expect(rows(page)).toHaveCount(1);
      await chip.click();
      await expect(rows(page)).toHaveCount(2);
    }

    await button(page, 'Open focus host menu').click();
    await page.locator('.item', { hasText: 'a.test' }).click();
    await expect(rows(page)).toHaveCount(1);
    await page.keyboard.press('Escape');
    await button(page, 'Remove focus host a.test').click();
    await expect(rows(page)).toHaveCount(2);

    await page.getByLabel('Select all visible sessions').check();
    const selection = page.locator('.bulk-bar');
    await expect(selection).toContainText('2 selected');
    await selection.getByRole('button', { name: 'Deselect' }).click();
    await expect(selection).toHaveCount(0);
  });

  test('a mock count that cannot be reset says so', async ({ page, request }) => {
    await add(request, '/admin/mock/rules', { location: { host: 'mock.test', mode: 'glob' }, responses: [{ status: 200, headers: {}, body: '' }] });
    await page.route('**/admin/mock/rules/*/reset', route => route.fulfill({ status: 500, json: { error: 'not now' } }));
    await gotoRail(page, 'Mock Server');
    await button(page, 'Reset mock call count for pushed').click();
    await expect(page.getByText('not now')).toBeVisible();
  });

  test('delete a script, a rule and a DNS override', async ({ page, request }) => {
    await add(request, '/admin/scripts', { code: '-- noop' });
    await gotoRail(page, 'Lua Scripts', 'Lua scripts');
    await page.getByText('pushed', { exact: true }).first().click();
    await button(page, 'Delete Lua script pushed').click();
    await button(page, 'Delete').click();
    await expect.poll(async () => (await (await request.get('/admin/scripts')).json()).map(s => s.name)).not.toContain('pushed');

    await add(request, '/admin/rule-sets', { location: { host: 'a.test' }, actions: [{ type: 'set_status', code: 418 }] });
    await gotoRail(page, 'Rules');
    await page.locator('.rule-row', { hasText: 'pushed' }).getByText('×').click();
    await button(page, 'Delete').click();
    await expect.poll(async () => (await (await request.get('/admin/rule-sets')).json()).map(s => s.name)).not.toContain('pushed');

    await request.put('/admin/dns/pushed.test', { data: { ip: '10.0.0.1' } });
    await gotoRail(page, 'DNS Override');
    await button(page, 'Delete DNS override pushed.test').click();
    await expect.poll(async () => Object.keys(await (await request.get('/admin/dns')).json())).not.toContain('pushed.test');
  });

  test('reset a mock and add replies to it', async ({ page, request }) => {
    const id = await add(request, '/admin/mock/rules', {
      location: { host: 'mocked.test', mode: 'glob' },
      responses: [{ status: 200, headers: {}, body: 'one' }],
    });
    await request.post('/admin/forward', { data: { method: 'GET', url: 'http://mocked.test/', headers: {}, body: '', apply_rules: true } });
    const mock = async () => (await (await request.get('/admin/mock/rules')).json()).find(rule => rule.id === id);
    expect((await mock()).call_count).toBe(1);
    await gotoRail(page, 'Mock Server');
    await button(page, 'Reset mock call count for pushed').click();
    await expect.poll(async () => (await mock()).call_count).toBe(0);

    await page.locator('.rule-row', { hasText: 'pushed' }).getByText('edit').click();
    await button(page, '+ Add reply').click();
    await expect(page.getByRole('region', { name: 'Reply 2' })).toBeVisible();
  });

  test('edit a breakpoint, and abort what it holds', async ({ page, request }) => {
    const received = [];
    await withServer((message, reply) => { received.push(message.url); reply.end(); }, async port => {
      await add(request, '/admin/breakpoints', { bp_type: 'Request', location: { path: '/held', mode: 'glob' } });
      await gotoRail(page, 'Breakpoints');
      const reply = request.post('/admin/forward', {
        data: { method: 'GET', url: `http://127.0.0.1:${port}/held`, headers: {}, body: '' },
      });
      await page.locator('.qrow', { hasText: '/held' }).click();
      const editor = page.locator('div', { has: button(page, 'Resume unchanged') }).last();
      await button(editor, 'Abort').click();
      await reply;
      expect(received).toEqual([]);

      await page.locator('.rule-row', { hasText: '/held' }).getByText('edit').click();
      await expect(page.getByRole('heading', { name: 'Edit breakpoint' })).toBeVisible();
    });
  });

  test('remove an action from a rule and a frame from a WebSocket request', async ({ page }) => {
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: /Add rule/ }).click();
    const actions = page.getByTitle('Remove action');
    await page.getByRole('button', { name: /Add action/ }).click();
    const count = await actions.count();
    await actions.last().click();
    await expect(actions).toHaveCount(count - 1);

    await page.goto('/');
    await button(page, 'Compose').click();
    await page.locator('.cmp-tab-new').click();
    await button(page, 'WS').click();
    await expect(page.getByLabel('WebSocket frame payload')).toHaveCount(1);
    await button(page, '+ Frame').click();
    await expect(page.getByLabel('WebSocket frame payload')).toHaveCount(2);
    await button(page, 'Remove WebSocket frame').last().click();
    await expect(page.getByLabel('WebSocket frame payload')).toHaveCount(1);
  });

  test('a click next to the keyboard shortcuts closes them', async ({ page }) => {
    await page.goto('/');
    await button(page, 'Open keyboard shortcuts').click();
    const shortcuts = page.getByRole('heading', { name: 'Keyboard shortcuts' });
    await shortcuts.click();
    await expect(shortcuts).toBeVisible();
    await page.locator('.modal-backdrop').click({ position: { x: 5, y: 5 } });
    await expect(shortcuts).toHaveCount(0);
  });
});
