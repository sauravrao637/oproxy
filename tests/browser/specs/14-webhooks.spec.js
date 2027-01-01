// @ts-check
const { test, expect } = require('@playwright/test');

test.describe('Webhooks', () => {
  test('webhooks view renders', async ({ page }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Webhooks', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Webhooks', exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: /Add webhook/ })).toBeVisible();
  });

  test('GET /admin/webhooks returns array', async ({ request }) => {
    const res = await request.get('/admin/webhooks');
    expect(res.ok()).toBeTruthy();
    const body = await res.json();
    expect(Array.isArray(body)).toBeTruthy();
  });

  test('create webhook via API and find it in list', async ({ request }) => {
    // Events serialized as snake_case: request_captured, response_captured
    const res = await request.post('/admin/webhooks', {
      data: {
        id: '',
        url: 'https://webhook.example.com/hook',
        events: ['request_captured'],
        enabled: true,
        secret: null,
      },
    });
    expect(res.ok()).toBeTruthy();
    const list = await (await request.get('/admin/webhooks')).json();
    const created = list.find(w => w.url === 'https://webhook.example.com/hook');
    expect(created).toBeTruthy();
    // Cleanup
    await request.delete(`/admin/webhooks/${created.id}`);
  });

  test('delete webhook removes it', async ({ request }) => {
    await request.post('/admin/webhooks', {
      data: { id: '', url: 'https://del.example.com/hook', events: ['response_captured'], enabled: false, secret: null },
    });
    const before = await (await request.get('/admin/webhooks')).json();
    const created = before.find(w => w.url === 'https://del.example.com/hook');
    expect(created).toBeTruthy();
    await request.delete(`/admin/webhooks/${created.id}`);
    const after = await (await request.get('/admin/webhooks')).json();
    expect(after.some(w => w.id === created.id)).toBeFalsy();
  });

  test('the secret is hidden, and failed calls say why', async ({ page, request }) => {
    const hook = { id: '', url: 'http://127.0.0.1:9/failing', events: ['request_captured'], enabled: true, secret: 'hush' };
    const { id } = await (await request.post('/admin/webhooks', { data: hook })).json();
    try {
      await page.route('**/admin/webhooks', async route => {
        const response = await route.fetch();
        const hooks = await response.json();
        const failed = { at: new Date().toISOString(), error: 'it could not be reached' };
        await route.fulfill({ response, json: hooks.map(h => ({ ...h, last_delivery: failed })) });
      });
      await page.goto('/');
      await page.getByRole('button', { name: 'Webhooks', exact: true }).click();
      await expect(page.locator('.rule-row', { hasText: hook.url })).toContainText('it could not be reached');
      await page.getByRole('button', { name: `Edit webhook ${hook.url}` }).click();
      const secret = page.getByLabel('Secret');
      await expect(secret).toHaveValue('hush');
      await expect(secret).toHaveAttribute('type', 'password');
    } finally {
      await request.delete(`/admin/webhooks/${id}`);
    }
  });

  test('a double click saves once', async ({ page, request }) => {
    await page.route('**/admin/webhooks', async route => {
      if (route.request().method() === 'POST') await new Promise(resolve => setTimeout(resolve, 300));
      await route.continue();
    });
    await page.goto('/');
    await page.getByRole('button', { name: 'Webhooks', exact: true }).click();
    await page.getByRole('button', { name: /Add webhook/ }).click();
    await page.locator('[name="name"]').fill('Clicked twice');
    await page.locator('[name="url"]').fill('http://127.0.0.1:9/hook');
    await page.getByRole('button', { name: 'Save', exact: true }).dblclick();
    await expect(page.locator('[name="url"]')).toBeHidden();
    const hooks = (await (await request.get('/admin/webhooks')).json()).filter(hook => hook.name === 'Clicked twice');
    for (const { id } of hooks) await request.delete(`/admin/webhooks/${id}`);
    expect(hooks).toHaveLength(1);
  });
});
