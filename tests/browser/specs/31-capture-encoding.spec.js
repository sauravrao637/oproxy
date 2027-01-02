// @ts-check
const { test, expect } = require('@playwright/test');
const { sampleSession, importSession, resetWorkspace } = require('./helpers');

test.describe('Encoded response captures', () => {
  test.beforeEach(async ({ request }) => {
    await request.delete('/admin/sessions');
    await resetWorkspace(request);
  });
  test.afterEach(async ({ request }) => { await request.delete('/admin/sessions'); });

  for (const mime of [null, 'text/plain', 'application/json']) {
    test(`opaque capture with ${mime || 'absent MIME'} is withheld until raw view`, async ({ page, request }) => {
      const bytes = Buffer.concat([Buffer.from('token=private-capture-secret;'), Buffer.from([255, 0, 31])]);
      const encoded = bytes.toString('base64');
      const session = sampleSession({ id: 'encoded-capture', responseHeaders: {
        'content-encoding': 'gzip', ...(mime ? { 'content-type': mime } : {}),
      }, responseBody: encoded });
      session.response.body_encoding = 'base64';
      session.tags = ['response-cut'];
      await importSession(request, session);
      const detail = await request.get('/api/sessions/encoded-capture');
      expect(detail.ok()).toBeTruthy();
      const { exchange: json } = await detail.json();
      expect(json.response.body_encoding).toBe('base64');
      expect(json.response.body).toBe(encoded);
      expect(json.response.headers).toEqual(session.response.headers);
      await page.goto('/');
      await expect(page.locator('tbody .tag-badge.response-cut')).toHaveAttribute('title', /at most the beginning/);
      await page.locator('tbody tr').first().click();
      await page.locator('.detail-tabs button', { hasText: 'Response' }).click();
      const panel = page.locator('.detail-panel');
      await expect(panel).toContainText('Encoded capture withheld');
      await expect(panel).toContainText('Only the beginning is shown');
      await expect(panel).not.toContainText(encoded);
      await expect(panel).not.toContainText('private-capture-secret');
      await expect(panel.locator('.code')).toHaveCount(0);
      await page.getByRole('button', { name: 'Raw', exact: true }).click();
      await page.getByRole('button', { name: 'Show raw', exact: true }).click();
      await expect(panel).toContainText(encoded);
      await expect(panel).toContainText('base64');
      await page.getByRole('button', { name: 'Redacted', exact: true }).click();
      await expect(panel).not.toContainText(encoded);
    });
  }

  for (const { name, mime, bytes, expected, plain } of [
    { name: 'Latin-1 page', mime: 'text/html; charset=iso-8859-1', bytes: Buffer.from('<h1>Café password=private-text-secret</h1>', 'latin1'), expected: '<h1>Café' },
    { name: 'UTF-8 text cut mid-character', mime: 'text/plain', bytes: Buffer.from('visible café').subarray(0, -1), expected: 'visible caf', plain: true },
  ]) {
    test(`${name} stays readable`, async ({ page, request }) => {
      const session = sampleSession({ id: 'text-bytes', responseHeaders: { 'content-type': mime }, responseBody: bytes.toString('base64') });
      session.response.body_encoding = 'base64';
      await importSession(request, session);
      const { exchange } = await (await request.get('/api/sessions/text-bytes')).json();
      expect(exchange.response.body).toBe(bytes.toString('base64'));
      await page.goto('/');
      await page.locator('tbody tr').first().click();
      await page.locator('.detail-tabs button', { hasText: 'Response' }).click();
      const panel = page.locator('.detail-panel');
      await expect(panel).toContainText(expected);
      await expect(panel).not.toContainText('Encoded capture withheld');
      await expect(panel).not.toContainText('private-text-secret');
      const raw = page.getByRole('button', { name: 'Raw', exact: true });
      if (plain) return expect(raw).toHaveCount(0);
      await raw.click();
      await page.getByRole('button', { name: 'Show raw', exact: true }).click();
      await expect(panel).toContainText(expected);
    });
  }

  test('ordinary JSON responses keep text storage and redacted/raw views', async ({ page, request }) => {
    const session = sampleSession({ id: 'text-capture', responseBody: '{"token":"private-text-secret","name":"visible-name"}' });
    await importSession(request, session);
    const detail = await request.get('/api/sessions/text-capture');
    expect(detail.ok()).toBeTruthy();
    const { exchange } = await detail.json();
    expect(exchange.response.body_encoding).toBeUndefined();
    expect(exchange.response.body).toBe(session.response.body);
    await page.goto('/');
    await page.locator('tbody tr').first().click();
    await page.locator('.detail-tabs button', { hasText: 'Response' }).click();
    const panel = page.locator('.detail-panel');
    await expect(panel).toContainText('visible-name');
    await expect(panel).not.toContainText('private-text-secret');
    await expect(panel).not.toContainText('Encoded capture withheld');
    await page.getByRole('button', { name: 'Raw', exact: true }).click();
    await page.getByRole('button', { name: 'Show raw', exact: true }).click();
    await expect(panel).toContainText('private-text-secret');
    await page.getByRole('button', { name: 'Redacted', exact: true }).click();
    await expect(panel).not.toContainText('private-text-secret');
  });

  test('legacy import remains readable and malformed marked import leaves sessions intact', async ({ request }) => {
    const legacy = sampleSession({ id: 'legacy-binary', responseHeaders: { 'content-type': 'image/png' }, responseBody: 'YWJj' });
    await importSession(request, legacy);
    const before = await (await request.get('/api/sessions/legacy-binary')).json();
    expect(before.exchange.response.body).toBe('YWJj');
    expect(before.exchange.response.body_encoding).toBe('base64');
    for (const marker of ['unknown', 1, 'base64']) {
      const invalid = sampleSession({ id: 'invalid', responseBody: '!' });
      invalid.response.body_encoding = marker;
      const result = await request.post('/admin/sessions/import', { data: { sessions: [invalid], merge: false } });
      expect(result.ok()).toBeFalsy();
      expect(await (await request.get('/api/sessions/legacy-binary')).json()).toEqual(before);
    }
  });
});
