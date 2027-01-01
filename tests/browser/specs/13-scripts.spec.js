// @ts-check
const { test, expect } = require('@playwright/test');

test.describe('Scripts (Lua)', () => {
  test('scripts view renders', async ({ page }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Lua Scripts', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Lua scripts', exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: /New script/ })).toBeVisible();
  });

  test('GET /admin/scripts returns array', async ({ request }) => {
    const res = await request.get('/admin/scripts');
    expect(res.ok()).toBeTruthy();
    const body = await res.json();
    expect(Array.isArray(body)).toBeTruthy();
  });

  test('create script via API and find it in list', async ({ request }) => {
    const res = await request.post('/admin/scripts', {
      data: { id: '', name: 'test-script', enabled: true, code: '-- noop' },
    });
    expect(res.ok()).toBeTruthy();
    const list = await (await request.get('/admin/scripts')).json();
    const created = list.find(s => s.name === 'test-script');
    expect(created).toBeTruthy();
    // Cleanup
    await request.delete(`/admin/scripts/${created.id}`);
  });

  test('delete script removes it', async ({ request }) => {
    await request.post('/admin/scripts', {
      data: { id: '', name: 'del-script', enabled: false, code: '-- del' },
    });
    const before = await (await request.get('/admin/scripts')).json();
    const created = before.find(s => s.name === 'del-script');
    expect(created).toBeTruthy();
    await request.delete(`/admin/scripts/${created.id}`);
    const after = await (await request.get('/admin/scripts')).json();
    expect(after.some(s => s.id === created.id)).toBeFalsy();
  });

  test('a new script changes nothing until it is turned on', async ({ page, request }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Lua Scripts', exact: true }).click();
    await page.getByRole('button', { name: /New script/ }).click();
    await page.getByRole('textbox', { name: 'Script name' }).fill('just-made');
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    await expect(page.locator('.script-item', { hasText: 'just-made' })).toBeVisible();
    const script = (await (await request.get('/admin/scripts')).json()).find(s => s.name === 'just-made');
    await request.delete(`/admin/scripts/${script.id}`);
    expect(script.enabled).toBe(false);
  });

  test('errors are shown, and unsaved code is kept', async ({ page, request }) => {
    const names = ['first-script', 'second-script'];
    for (const name of names) await request.post('/admin/scripts', { data: { id: '', name, enabled: true, code: '-- noop' } });
    const created = async () => (await (await request.get('/admin/scripts')).json()).filter(s => names.includes(s.name));
    try {
      await page.goto('/');
      const open = name => page.getByRole('button', { name, exact: true }).click();
      await open('Lua Scripts');
      const code = page.getByLabel('Lua script code');
      const pick = name => page.locator('.script-item', { hasText: name }).getByRole('button', { name }).last().click();
      await pick('first-script');
      await code.fill('x = 1\nif then');
      await page.getByRole('button', { name: 'Save Lua script first-script' }).click();
      await expect(page.locator('.ui-toast')).toContainText('line 2:');
      expect((await created())[0].code).toBe('-- noop');

      await pick('second-script');
      await expect(code).toHaveValue('-- noop');
      await open('Webhooks');
      await open('Lua Scripts');
      await pick('first-script');
      await expect(code).toHaveValue('x = 1\nif then');

      await code.fill('print("seen", request.method)\nrequest.nope.x = 1');
      await page.getByRole('button', { name: 'Save Lua script first-script' }).click();
      await expect(page.getByRole('button', { name: 'Save Lua script first-script' })).toBeDisabled();
      await request.post('/admin/forward', { data: { method: 'GET', url: 'http://127.0.0.1:9/', headers: {}, body: '' } });
      const output = page.getByRole('log', { name: 'Script output' });
      await expect(output).toContainText('seen\tGET', { timeout: 10000, useInnerText: true });
      await expect(output).toContainText('line 2:');
    } finally {
      for (const { id } of await created()) await request.delete(`/admin/scripts/${id}`);
    }
  });

  test('saved code does not hide what others save later', async ({ page, request }) => {
    const { id } = await (await request.post('/admin/scripts', { data: { id: '', name: 'shared', enabled: false, code: '-- start' } })).json();
    const open = name => page.getByRole('button', { name, exact: true }).click();
    try {
      await page.goto('/');
      await open('Lua Scripts');
      await page.locator('.script-item', { hasText: 'shared' }).getByRole('button', { name: 'shared' }).last().click();
      const code = page.getByLabel('Lua script code');
      await code.fill('-- mine');
      const save = page.getByRole('button', { name: 'Save Lua script shared' });
      await save.click();
      await expect(save).toBeDisabled();
      await request.put(`/admin/scripts/${id}`, { data: { id, name: 'shared', enabled: false, code: '-- theirs' } });
      await open('Webhooks');
      await open('Lua Scripts');
      await page.locator('.script-item', { hasText: 'shared' }).getByRole('button', { name: 'shared' }).last().click();
      await expect(code).toHaveValue('-- theirs');
    } finally {
      await request.delete(`/admin/scripts/${id}`);
    }
  });

  test('a slow answer does not bring old code back', async ({ page, request }) => {
    const { id } = await (await request.post('/admin/scripts', { data: { id: '', name: 'quick', enabled: false, code: '-- start' } })).json();
    try {
      await page.goto('/');
      await page.getByRole('button', { name: 'Lua Scripts', exact: true }).click();
      await page.locator('.script-item', { hasText: 'quick' }).getByRole('button', { name: 'quick' }).last().click();
      const code = page.getByLabel('Lua script code');
      const save = page.getByRole('button', { name: 'Save Lua script quick' });

      let answer;
      const held = new Promise(resolve => { answer = resolve; });
      const asked = new Promise(resolve => page.route('**/admin/scripts', async route => {
        const response = await route.fetch();
        resolve();
        await held;
        await route.fulfill({ response });
      }, { times: 1 }));
      await code.fill('-- one');
      await save.click();
      await asked;
      await code.fill('-- two');
      await save.click();
      await expect(save).toBeDisabled();
      const late = page.waitForResponse('**/admin/scripts');
      answer();
      await late;
      await page.waitForTimeout(200);
      await expect(code).toHaveValue('-- two');
    } finally {
      await request.delete(`/admin/scripts/${id}`);
    }
  });
});
