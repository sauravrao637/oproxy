// @ts-check
const fs = require('fs');
const { test, expect } = require('@playwright/test');
const { exportHar, importSession, resetWorkspace, sampleSession } = require('./helpers');

const PNG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0xff, 0x00]).toString('base64');

test.describe('HAR export from the UI', () => {
  test.beforeEach(async ({ page, request }) => {
    await request.delete('/admin/sessions');
    await resetWorkspace(request);
    const image = sampleSession({
      id: 'image',
      uri: 'http://example.test/logo.png?token=url-secret',
      responseHeaders: { 'content-type': 'image/png' },
      responseBody: PNG,
    });
    image.response.body_encoding = 'base64';
    image.metrics.response_size_bytes = 6;
    await importSession(request, image);
    await importSession(request, sampleSession({ id: 'other', host: 'other.test' }), true);
    await page.goto('/');
    await expect(page.locator('tbody tr')).toHaveCount(2);
  });

  test.afterEach(async ({ request }) => { await request.delete('/admin/sessions'); });

  async function save(page, trigger) {
    const [download] = await Promise.all([page.waitForEvent('download'), trigger()]);
    const text = fs.readFileSync(await download.path(), 'utf8');
    return { name: download.suggestedFilename(), text, entries: JSON.parse(text).log.entries };
  }

  test('redacted export hides secrets and explains missing bodies', async ({ page, request }) => {
    const { name, text, entries } = await save(page, () => exportHar(page, /^Redacted/));
    expect(name).toBe('oproxy-session.har');
    expect(text).not.toContain('url-secret');
    const image = entries.find(entry => entry._oproxy_id === 'image');
    expect(image.response.content.text).toBeUndefined();
    expect(image.response.content.comment).toContain('raw export');

    await request.post('/admin/sessions/import/har?merge=false', { data: JSON.parse(text) });
    await page.reload();
    await page.locator('tbody tr', { hasText: 'logo.png' }).click();
    await page.locator('.detail-tabs button', { hasText: 'Response' }).click();
    await expect(page.locator('.detail-panel')).toContainText('body not saved with this session (6 B reported)');
  });

  test('raw export needs confirmation and keeps everything', async ({ page }) => {
    let downloads = 0;
    page.on('download', () => { downloads += 1; });
    await exportHar(page, /^Raw/);
    const dialog = page.getByRole('alertdialog');
    await expect(dialog).toContainText('passwords, tokens and cookies');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(dialog).toHaveCount(0);
    expect(downloads).toBe(0);

    await exportHar(page, /^Raw/);
    const { name, text, entries } = await save(page, () => page.getByRole('button', { name: 'Export raw' }).click());
    expect(name).toBe('oproxy-session-raw.har');
    expect(text).toContain('url-secret');
    const { content } = entries.find(entry => entry._oproxy_id === 'image').response;
    expect(content).toMatchObject({ text: PNG, encoding: 'base64' });
  });

  test('selected sessions offer the same choices', async ({ page }) => {
    await page.locator('tbody tr', { hasText: 'other.test' }).locator('input[type="checkbox"], .cb').first().click();
    const { name, entries } = await save(page, async () => {
      await page.getByRole('button', { name: 'Export HAR', exact: true }).click();
      await page.getByRole('menuitem', { name: /^Redacted/ }).click();
    });
    expect(name).toBe('oproxy-selected.har');
    expect(entries.map(entry => entry._oproxy_id)).toEqual(['other']);
  });

  test('the menu works from the keyboard', async ({ page }) => {
    const button = page.getByTitle('Export as HAR');
    await button.focus();
    await page.keyboard.press('Enter');
    await expect(page.getByRole('menuitem', { name: /^Redacted/ })).toBeFocused();
    await page.keyboard.press('ArrowDown');
    await expect(page.getByRole('menuitem', { name: /^Raw/ })).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(page.getByRole('menu')).toHaveCount(0);
    await expect(button).toBeFocused();
  });
});
