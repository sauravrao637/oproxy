// @ts-check
const http = require('node:http');
const { test, expect } = require('@playwright/test');
const { gotoRail, withServer } = require('./helpers');

/** Sends a request through oproxy and returns the body of the reply. */
const viaProxy = (baseURL, target, headers = {}) => new Promise((resolve, reject) => {
  const { hostname, port } = new URL(baseURL);
  http.get({ hostname, port, path: target, headers: { host: new URL(target).host, ...headers } }, reply => {
    const chunks = [];
    reply.on('data', chunk => chunks.push(chunk)).on('end', () => resolve(Buffer.concat(chunks)));
  }).on('error', reject);
});

test.describe('Rules page', () => {
  const created = [];
  const add = async (request, path, rule) => {
    const reply = await request.post(path, { data: { id: '', enabled: true, ...rule } });
    expect(reply.ok()).toBeTruthy();
    created.push(`${path}/${(await reply.json()).id}`);
  };
  test.afterEach(async ({ request }) => {
    for (const path of created.splice(0)) await request.delete(path);
    await request.post('/admin/throttling', { data: { enabled: false, latency_ms: 0, bandwidth_limit_kbps: 0 } });
  });

  test('"Show disabled" works on every tab', async ({ page, request }) => {
    await add(request, '/admin/access-rules', { name: 'Sleeping', enabled: false, action: 'block', location: { host: 'a.test' } });
    await gotoRail(page, 'Rules');
    await page.locator('.surface-tabs .tab', { hasText: 'Access' }).click();
    await expect(page.locator('.rule-row', { hasText: 'Sleeping' })).toBeVisible();
    await page.getByLabel('Show disabled').uncheck();
    await expect(page.locator('.rule-row')).toHaveCount(0);
    await expect(page.getByText('All rules are disabled')).toBeVisible();
  });

  test('throttling is marked on once it is applied, and choices are kept', async ({ page }) => {
    await page.goto('/');
    await page.getByTitle('Open throttling').click();
    const tab = page.locator('.surface-tabs .tab', { hasText: 'Throttling' });
    await expect(tab).toHaveClass(/on/);
    await page.getByRole('button', { name: '3G fast' }).click();
    await expect(page.getByText('Not applied yet')).toBeVisible();
    await expect(tab).not.toContainText('●');
    await page.getByRole('button', { name: 'Mock Server', exact: true }).click();
    await page.getByTitle('Open throttling').click();
    await expect(page.getByText('80 ms')).toBeVisible();
    await page.getByRole('button', { name: 'Apply throttling' }).click();
    await expect(tab).toContainText('●');
    await expect(page.getByTitle('Open throttling')).toContainText('80 ms', { timeout: 2000 });
  });

  test('says so when rules cannot be loaded', async ({ page }) => {
    await page.route('**/admin/rule-sets', route => route.fulfill({ status: 503 }));
    await gotoRail(page, 'Rules');
    await expect(page.getByRole('alert')).toContainText('did not answer (HTTP 503)');
    await expect(page.getByText('No rule sets')).toBeHidden();
  });

  test('an invalid pattern is pointed out while it is typed', async ({ page }) => {
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: 'Add rule' }).click();
    await page.locator('select:has(option[value="regex"])').selectOption('regex');
    await page.getByPlaceholder('/api/*').fill('(');
    await expect(page.getByText(/Invalid regular expression/)).toBeVisible();
  });

  test('the example of a query is one that the mode takes', async ({ page, request }) => {
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: 'Add rule' }).click();
    await page.getByRole('button', { name: /Advanced filters/ }).click();
    const query = page.getByPlaceholder('key=value');
    for (const mode of ['glob', 'regex']) {
      await page.locator('select:has(option[value="regex"])').selectOption(mode);
      const example = await query.getAttribute('placeholder');
      expect(example).toBe({ glob: '*key=value*', regex: 'key=value' }[mode]);
      await add(request, '/admin/access-rules', { name: mode, enabled: true, action: 'allow', location: { host: 'a.test', mode, query: example } });
    }
  });

  test('rules for a kind of traffic find it in replies, in any charset', async ({ request, baseURL }) => {
    const mark = (name, application_protocol, applies_to = 'response') => add(request, '/admin/rule-sets', {
      name, applies_to, location: { application_protocol },
      actions: [{ type: 'replace_body', pattern: 'ü', replacement: 'é' }],
    });
    await mark('latin', 'http');
    await add(request, '/admin/rule-sets', {
      name: 'sse', applies_to: 'response', location: { application_protocol: 'sse' },
      actions: [{ type: 'set_status', code: 299 }],
    });
    const answer = (req, res) => {
      const events = req.url === '/events';
      res.writeHead(200, { 'content-type': events ? 'text/event-stream' : 'text/html; charset=iso-8859-1' });
      res.end(events ? 'data: 1\n\n' : Buffer.from('gr\xfcn', 'latin1'));
    };
    await withServer(answer, async port => {
      const reply = await viaProxy(baseURL, `http://127.0.0.1:${port}/text`);
      expect(reply.toString('latin1')).toBe('gr\xe9n');
      await viaProxy(baseURL, `http://127.0.0.1:${port}/events`);
      await expect.poll(async () => {
        const list = await (await request.get('/api/sessions')).json();
        return list.sessions.find(s => s.request.uri.endsWith(`:${port}/events`))?.response?.status;
      }).toBe(299);
    });
  });

  test('the preview of a pattern heeds its flags', async ({ page }) => {
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: 'Add rule' }).click();
    await page.locator('select:has(option[value="regex"])').selectOption('regex');
    const path = page.getByPlaceholder('/api/*');
    await path.fill('(?i)^/API/1');
    await expect(page.getByText('e.g. matches: /api/123')).toBeVisible();
    await path.fill('(?x) ^/api');
    await expect(page.getByText(/matches/)).toBeHidden();
  });

  test('a late failure of one page does not show on the next', async ({ page }) => {
    let fail = () => {};
    await page.route('**/admin/rule-sets', route => { fail = () => route.fulfill({ status: 500 }); });
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: 'DNS Override', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'DNS Override' })).toBeVisible();
    const failed = page.waitForResponse('**/admin/rule-sets');
    fail();
    await failed;
    await page.waitForTimeout(200);
    await expect(page.getByRole('alert')).toBeHidden();
  });
});
