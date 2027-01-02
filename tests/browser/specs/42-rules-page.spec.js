// @ts-check
const http = require('node:http');
const fs = require('node:fs');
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

  test('asks before a dialog replaces what someone else saved', async ({ page, request }) => {
    const url = '/admin/access-rules';
    await add(request, url, { name: 'Shared', action: 'block', location: { host: 'a.test' } });
    const saved = async () => (await (await request.get(url)).json()).find(rule => rule.name.startsWith('Shared'));
    await gotoRail(page, 'Rules');
    await page.locator('.surface-tabs .tab', { hasText: 'Access' }).click();
    await page.locator('.rule-row', { hasText: 'Shared' }).getByText('edit').click();
    const before = await saved();
    await request.put(`${url}/${before.id}`, { data: { ...before, action: 'allow' } });
    await page.getByPlaceholder('api.example.com').fill('b.test');
    const save = page.getByRole('button', { name: 'Save', exact: true });
    await save.click();
    const question = page.getByRole('alertdialog').filter({ hasText: 'changed elsewhere since you opened it' });
    await question.getByRole('button', { name: 'Cancel' }).click();
    expect(await saved()).toMatchObject({ action: 'allow', location: { host: 'a.test' } });
    await save.click();
    await question.getByRole('button', { name: 'Replace' }).click();
    await expect.poll(saved).toMatchObject({ action: 'block', location: { host: 'b.test' } });
  });

  test('a question mark in a path is explained', async ({ page }) => {
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: 'Add rule' }).click();
    await page.getByPlaceholder('/api/*').fill('/items?y=1');
    await expect(page.getByText(/stands for any one character/)).toBeVisible();
    await expect(page.getByText(/e\.g\. matches/)).toBeHidden();
  });

  test('limits that the sliders do not reach are shown as they are', async ({ page, request }) => {
    await request.post('/admin/throttling', { data: { enabled: true, latency_ms: 2000, bandwidth_limit_kbps: 400 } });
    await gotoRail(page, 'Rules');
    await page.locator('.surface-tabs .tab', { hasText: 'Throttling' }).click();
    await expect(page.getByLabel(/latency/i)).toHaveValue('2000');
    await page.getByRole('button', { name: '3G slow' }).click();
    await expect(page.getByRole('button', { name: '3G slow' })).toHaveAttribute('aria-pressed', 'true');
    await page.getByLabel(/latency/i).fill('300');
    await expect(page.getByRole('button', { name: '3G slow' })).toHaveAttribute('aria-pressed', 'false');
  });

  test('a fixture is previewed as what it is', async ({ page, request }) => {
    const files = {
      'dot.png': Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==', 'base64'),
      'raw.bin': Buffer.from([0xff, 0xfe, 0x00, 0x01]),
      'plain.txt': Buffer.from('grüße'),
    };
    for (const [name, data] of Object.entries(files)) {
      await request.post(`/admin/map-local-rules/fixtures/${name}`, { data });
      created.push(`/admin/map-local-rules/fixtures/${name}`);
    }
    await gotoRail(page, 'Rules');
    await page.locator('.surface-tabs .tab', { hasText: 'Fixtures' }).click();
    const open = async name => {
      await page.getByRole('button', { name: `Preview ${name}` }).click();
      return page.getByRole('dialog', { name: `Preview — ${name}` });
    };
    const close = dialog => dialog.getByRole('button', { name: 'Close' }).click();
    const picture = await open('dot.png');
    await expect.poll(() => picture.getByAltText('dot.png').evaluate(img => img.naturalWidth)).toBe(1);
    await close(picture);
    const binary = await open('raw.bin');
    await expect(binary).toContainText('raw.bin is not text (4 B)');
    await close(binary);
    await expect(await open('plain.txt')).toContainText('grüße');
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

  test('rules that are here already are not imported twice', async ({ page, request }) => {
    const rule = { name: 'Here', enabled: true, action: 'block', location: { host: 'a.test' } };
    await add(request, '/admin/access-rules', rule);
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: 'Access', exact: true }).click();
    await expect(page.getByText('a.test')).toBeVisible();
    const [download] = await Promise.all([page.waitForEvent('download'), page.getByTitle('Export rules as JSON').click()]);
    const exported = JSON.parse(fs.readFileSync(await download.path(), 'utf8'));
    const rules = [...exported, { ...exported.at(-1), name: 'New' }];
    const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.getByTitle('Import rules from JSON').click()]);
    await chooser.setFiles({ name: 'rules.json', mimeType: 'application/json', buffer: Buffer.from(JSON.stringify(rules)) });
    await expect(page.getByText(`Imported 1 rule, left out ${exported.length} already here`)).toBeVisible();
    const saved = await (await request.get('/admin/access-rules')).json();
    created.push(`/admin/access-rules/${saved.at(-1).id}`);
    expect(saved.map(r => r.name)).toEqual(rules.map(r => r.name));

    // Someone deletes a rule that this page still shows.
    await request.delete(`/admin/access-rules/${saved.at(-1).id}`);
    const [again] = await Promise.all([page.waitForEvent('filechooser'), page.getByTitle('Import rules from JSON').click()]);
    await again.setFiles({ name: 'rules.json', mimeType: 'application/json', buffer: Buffer.from(JSON.stringify(rules)) });
    const restored = async () => (await (await request.get('/admin/access-rules')).json()).find(r => r.name === 'New');
    await expect.poll(restored).toBeTruthy();
    created.push(`/admin/access-rules/${(await restored()).id}`);
  });

  test('changes to fixtures that fail say so', async ({ page, request }) => {
    await request.post('/admin/map-local-rules/fixtures/kept.txt', { data: 'text', headers: { 'content-type': 'text/plain' } });
    await page.route('**/fixtures/*.txt', route => {
      const refusal = { DELETE: 'the disk is read-only', POST: 'the disk is full' }[route.request().method()];
      return refusal ? route.fulfill({ status: 500, json: { error: refusal } }) : route.continue();
    });
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: 'Fixtures', exact: true }).click();
    await page.getByText('kept.txt').locator('..').getByRole('button', { name: 'Delete' }).click();
    await page.getByRole('alertdialog').getByRole('button', { name: 'Delete' }).click();
    await expect(page.getByText('the disk is read-only')).toBeVisible();
    const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.getByRole('button', { name: /Upload/ }).click()]);
    await chooser.setFiles({ name: 'new.txt', mimeType: 'text/plain', buffer: Buffer.from('text') });
    await expect(page.getByText('the disk is full')).toBeVisible();
    await request.delete('/admin/map-local-rules/fixtures/kept.txt');
  });

  test('an uploaded fixture keeps every byte', async ({ page, request, baseURL }) => {
    const image = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0, 0xff, 0xfe, 0x80]);
    await gotoRail(page, 'Rules');
    await page.getByRole('button', { name: 'Fixtures', exact: true }).click();
    const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.getByRole('button', { name: /Upload/ }).click()]);
    await chooser.setFiles({ name: 'bytes.png', mimeType: 'image/png', buffer: image });
    await expect(page.getByText('bytes.png')).toBeVisible();
    created.push('/admin/map-local-rules/fixtures/bytes.png');
    await add(request, '/admin/map-local-rules', {
      name: 'Image', location: { host: 'image.test', mode: 'glob' }, file_path: 'bytes.png',
    });
    expect(await viaProxy(baseURL || '', 'http://image.test/')).toEqual(image);

    await page.goto('/');
    await gotoRail(page, 'Rules');
    await page.locator('.surface-tabs .tab', { hasText: 'Map Local' }).click();
    await page.locator('.rule-row', { hasText: 'Image' }).getByRole('button', { name: 'edit', exact: true }).click();
    await page.getByRole('button', { name: 'paste', exact: true }).click();
    await expect(page.getByText('is not text, so it can only be replaced by an upload')).toBeVisible();
    await expect(page.getByText('Paste content below')).toHaveCount(0);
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
