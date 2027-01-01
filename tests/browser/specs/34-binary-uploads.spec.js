// @ts-check
const http = require('http');
const fs = require('fs');
const { test, expect } = require('@playwright/test');
const { exportHar, gotoRail, resetWorkspace } = require('./helpers');

// Not valid text: every byte value, after a PNG signature.
const UPLOAD = Buffer.from([0x89, 0x50, 0x4e, 0x47, ...Array(256).keys()]);

test.describe('Binary uploads', () => {
  /** @type {import('http').Server} */ let server;
  /** @type {Buffer[]} */ let received;
  /** @type {import('http').IncomingHttpHeaders[]} */ let headers;
  let target;

  test.beforeEach(async ({ page, request, baseURL }) => {
    received = [];
    headers = [];
    server = http.createServer((req, res) => {
      const chunks = [];
      req.on('data', chunk => chunks.push(chunk));
      req.on('end', () => { received.push(Buffer.concat(chunks)); headers.push(req.headers); res.end('ok'); });
    });
    await new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(undefined)));
    target = `127.0.0.1:${/** @type {any} */ (server.address()).port}`;

    await request.delete('/admin/sessions');
    await resetWorkspace(request);
    await removeBreakpoints(request);
    await upload(new URL(baseURL || ''), target);
    await page.goto('/');
    await expect(page.locator('tbody tr')).toHaveCount(1);
  });

  test.afterEach(async ({ request }) => {
    server.close();
    await removeBreakpoints(request);
    await request.delete('/admin/sessions');
  });

  async function removeBreakpoints(request) {
    const rules = await (await request.get('/admin/breakpoints')).json();
    for (const rule of rules) await request.delete(`/admin/breakpoints/${rule.id}`);
  }

  function upload(proxy, host, mime = { 'content-type': 'image/png' }) {
    return new Promise((resolve, reject) => {
      const req = http.request({
        host: '127.0.0.1', port: proxy.port, method: 'POST', path: `http://${host}/upload`,
        headers: { host, ...mime, 'content-length': UPLOAD.length },
      }, res => { res.resume(); res.on('end', resolve); });
      req.on('error', reject);
      req.end(UPLOAD);
    });
  }

  async function expectExact(count) {
    await expect.poll(() => received.length).toBe(count);
    expect(received[count - 1].equals(UPLOAD)).toBe(true);
  }

  async function openRequestTab(page) {
    await page.locator('tbody tr').first().click();
    await page.locator('.detail-tabs button', { hasText: 'Request' }).click();
  }

  async function showRaw(page) {
    await page.getByRole('button', { name: 'Raw', exact: true }).click();
    await page.getByRole('button', { name: 'Show raw', exact: true }).click();
  }

  test('replay, from the panel and after saving and loading, sends the same bytes', async ({ page, request }) => {
    await expectExact(1);
    await page.locator('tbody tr').first().click();
    await page.getByTitle('Replay this request').click();
    await expectExact(2);

    const { sessions } = await (await request.get('/api/sessions')).json();
    expect((await request.post('/admin/sessions/save', { data: { path: 'binary-upload.json' } })).ok()).toBe(true);
    await request.delete('/admin/sessions');
    expect((await request.post('/admin/sessions/load', { data: { path: 'binary-upload.json' } })).ok()).toBe(true);
    await page.reload();
    await expect(page.locator('tbody tr')).toHaveCount(sessions.length);
    await page.locator('tbody tr').first().click();
    await page.getByTitle('Replay this request').click();
    await expectExact(3);
  });

  test('details describe the body and download it exactly', async ({ page }) => {
    await openRequestTab(page);
    const panel = page.locator('.detail-panel');
    await expect(panel).toContainText('260 B · binary/base64');
    await expect(panel).toContainText('withheld in redacted view');
    await showRaw(page);
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      page.getByRole('button', { name: 'Download body' }).click(),
    ]);
    expect(download.suggestedFilename()).toBe('body.bin');
    expect(fs.readFileSync(await download.path()).equals(UPLOAD)).toBe(true);
  });

  test('Compose sends it unchanged, and can replace it with text', async ({ page }) => {
    await page.locator('tbody tr').first().click();
    await page.getByTitle('Send to builder').click();
    await page.getByRole('button', { name: /^Body/ }).click();
    await expect(page.getByText('Binary body, 260 B.')).toBeVisible();
    await page.getByRole('button', { name: /^Send/ }).click();
    await expectExact(2);

    await page.getByRole('button', { name: 'Replace with text' }).click();
    await page.getByLabel('Request body', { exact: true }).fill('plain');
    await page.getByRole('button', { name: /^Send/ }).click();
    await expect.poll(() => received.length).toBe(3);
    expect(received[2].toString()).toBe('plain');
  });

  test('Compose does not invent a content type', async ({ page, request, baseURL }) => {
    await request.delete('/admin/sessions');
    await upload(new URL(baseURL || ''), target, {});
    await page.reload();
    await page.locator('tbody tr').first().click();
    await page.getByTitle('Send to builder').click();
    await page.getByRole('button', { name: /^Send/ }).click();
    await expectExact(3);
    expect(headers[2]['content-type']).toBeUndefined();
  });

  test('a raw HAR brings it back and a redacted one leaves it out', async ({ page, request }) => {
    await exportHar(page, /^Raw/);
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      page.getByRole('button', { name: 'Export raw' }).click(),
    ]);
    const har = JSON.parse(fs.readFileSync(await download.path(), 'utf8'));
    await request.post('/admin/sessions/import/har?merge=false', { data: har });
    await page.reload();
    await page.locator('tbody tr').first().click();
    await page.getByTitle('Replay this request').click();
    await expectExact(2);

    const redacted = await (await request.get('/admin/sessions/export/har')).json();
    const { postData } = redacted.log.entries[0].request;
    expect(postData.text).toBe('');
    expect(postData.comment).toContain('raw export');
  });

  test('a breakpoint passes it on unchanged when its headers are edited', async ({ page, request, baseURL }) => {
    await request.post('/admin/breakpoints', {
      data: { id: '', location: { path: '/upload', mode: 'glob', methods: [] }, bp_type: 'Request', enabled: true },
    });
    await gotoRail(page, 'Breakpoints');
    const done = upload(new URL(baseURL || ''), target);
    await page.locator('.qrow').click();
    await expect(page.locator('.qrow .url')).toHaveText(`http://${target}/upload`);
    await expect(page.getByText('Request Body (binary, read-only)')).toBeVisible();
    const editor = page.locator('textarea').nth(1);
    await editor.fill(`${await editor.inputValue()}\nx-edited: yes`);
    await page.getByRole('button', { name: 'Modify & Resume' }).click();
    await done;
    await expectExact(2);
  });

  test('copying cURL from the list says how to get the body', async ({ page, context }) => {
    await context.grantPermissions(['clipboard-read', 'clipboard-write']);
    await page.locator('tbody tr').first().click({ button: 'right' });
    await page.getByRole('menuitem', { name: /curl/i }).first().click();
    await expect(page.locator('.ui-toast')).toContainText('body.bin');
    expect(await page.evaluate(() => navigator.clipboard.readText())).toContain("--data-binary '@body.bin'");
  });
});
