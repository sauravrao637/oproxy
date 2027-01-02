// @ts-check
const fs = require('fs');
const { test, expect } = require('@playwright/test');
const { gotoRail, resetWorkspace, sampleSession } = require('./helpers');

// Problems found by using the UI by hand in an ordinary laptop window.
test.use({ viewport: { width: 1400, height: 900 } });

test.describe('Everyday use', () => {
  const importAll = async (request, ids) => {
    const sessions = ids.map((id, i) => sampleSession({
      id, host: 'everyday.example.com', uri: `http://everyday.example.com/orders/${id}`,
      timestamp: `2026-01-01T10:00:0${i}Z`,
      requestBody: JSON.stringify(Object.fromEntries([...Array(60).keys()].map(n => [`field${n}`, `${id}-${n}`]))),
    }));
    expect((await request.post('/admin/sessions/import', { data: { sessions, merge: false } })).ok()).toBe(true);
  };

  test.beforeEach(async ({ page, request }) => {
    await resetWorkspace(request);
    await importAll(request, ['one', 'two', 'three']);
    await page.goto('/');
    await expect(page.locator('tbody tr')).toHaveCount(3);
  });

  test.afterEach(async ({ request }) => {
    await request.delete('/admin/sessions');
  });

  const box = async (locator) => {
    const bounds = await locator.boundingBox();
    if (!bounds) throw new Error('not displayed');
    return bounds;
  };

  test('paths and detail controls are visible next to each other', async ({ page }) => {
    await page.locator('tbody tr').first().click();
    const panel = await box(page.locator('.detail-panel'));
    const path = await box(page.locator('tbody .cell-path').first());
    expect(path.width).toBeGreaterThan(100);
    expect(path.x + path.width).toBeLessThanOrEqual(panel.x);
    for (const button of await page.locator('.detail-panel .detail-header button').all()) {
      const { x, width } = await box(button);
      expect(x + width, await button.innerText()).toBeLessThanOrEqual(1400);
    }
  });

  test('an empty list says so in the middle of its panel', async ({ page, request }) => {
    await request.delete('/admin/sessions');
    await page.setViewportSize({ width: 1024, height: 768 });
    await page.reload();
    const list = await box(page.locator('.table-wrap'));
    const message = await box(page.locator('.table-wrap .empty .mute'));
    const middle = ({ x, width }) => x + width / 2;
    expect(Math.abs(middle(message) - middle(list))).toBeLessThan(10);
  });

  test('Back and the address lead to the page before', async ({ page }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Rules', exact: true }).click();
    await page.getByRole('button', { name: 'DNS Override', exact: true }).click();
    await expect(page).toHaveURL(/#dns$/);
    const title = name => page.getByRole('heading', { name, exact: true });
    await page.goBack();
    await expect(title('Rules')).toBeVisible();
    await page.goForward();
    await expect(title('DNS Override')).toBeVisible();
    await page.goto('/?again#webhooks');
    await expect(title('Webhooks')).toBeVisible();
  });

  test('the notice about a lost connection leaves the page in place', async ({ page }) => {
    await page.route('**/api/sessions/stream', route => route.abort());
    await page.goto('/');
    const notice = page.locator('.proxy-down-banner');
    await expect(notice).toBeVisible({ timeout: 10000 });
    const [banner, rail, status] = await Promise.all([notice, page.locator('.rail'), page.locator('.statusbar')].map(box));
    expect(rail.y - (banner.y + banner.height)).toBeLessThan(10);
    expect(status.y - (rail.y + rail.height)).toBeCloseTo(0, 0);
    expect(status.y + status.height).toBeCloseTo(page.viewportSize().height, 0);
  });

  test('a session says when rules could not change its body', async ({ page, request }) => {
    const session = { ...sampleSession({ id: 'skipped', uri: 'http://h.example.com/skipped' }), tags: ['response-cut', 'body-rules-skipped'] };
    await request.post('/admin/sessions/import', { data: { sessions: [session], merge: false } });
    await page.reload();
    await page.locator('tbody tr', { hasText: '/skipped' }).click();
    await page.locator('.detail-tabs button', { hasText: 'Response' }).click();
    await expect(page.locator('.detail-panel')).toContainText('could not change this body');
    await expect(page.locator('.detail-panel')).toContainText('Only the beginning is shown');
    await page.locator('.detail-tabs button', { hasText: 'Request' }).click();
    await expect(page.locator('.detail-panel')).not.toContainText('Only the beginning is shown');
  });

  test('a very long line is painted', async ({ page, request }) => {
    const session = sampleSession({ id: 'long', uri: 'http://h.example.com/long', responseBody: 'A'.repeat(3_000_000) });
    await request.post('/admin/sessions/import', { data: { sessions: [session], merge: false } });
    await page.reload();
    await page.locator('tbody tr', { hasText: '/long' }).click();
    await page.locator('.detail-tabs button', { hasText: 'Response' }).click();
    // Browsers paint nothing of it unless it wraps.
    const code = page.locator('.code-body');
    await expect(code).toBeVisible();
    expect(await code.evaluate(e => e.scrollWidth - e.clientWidth)).toBeLessThan(10);
    expect(await code.evaluate(e => e.scrollHeight)).toBeGreaterThan(10_000);
  });

  test('a selection does not outlive its sessions', async ({ page, request }) => {
    await page.locator('tbody tr').first().getByRole('checkbox').check();
    await expect(page.locator('.bulk-bar')).toContainText('1 selected');
    await page.getByTitle('Clear all sessions').click();
    await page.getByRole('alertdialog').getByRole('button', { name: 'Clear' }).click();
    // Exporting a stale selection used to export everything.
    await expect(page.locator('.bulk-bar')).toHaveCount(0);

    await importAll(request, ['four', 'five']);
    await page.reload();
    await page.locator('tbody tr').first().getByRole('checkbox').check();
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      (async () => {
        await page.locator('.bulk-bar').getByRole('button', { name: 'Export HAR' }).click();
        await page.getByRole('menuitem', { name: /^Redacted/ }).click();
      })(),
    ]);
    expect(JSON.parse(fs.readFileSync(await download.path(), 'utf8')).log.entries).toHaveLength(1);
  });

  test('a long comparison scrolls above its button and keeps the keyboard', async ({ page }) => {
    await page.locator('tbody tr').nth(0).getByRole('checkbox').check();
    await page.locator('tbody tr').nth(1).getByRole('checkbox').check();
    const compare = page.getByRole('button', { name: 'Compare' });
    await compare.click();
    const dialog = page.getByRole('dialog', { name: 'Compare sessions' });
    const response = dialog.getByRole('heading', { name: 'Response' });
    await response.scrollIntoViewIfNeeded();
    const close = dialog.getByRole('button', { name: 'Close' });
    const last = await box(dialog.locator('.diff-section').last());
    const button = await box(close);
    expect(last.y + last.height).toBeLessThanOrEqual(button.y);
    expect(button.y + button.height).toBeLessThanOrEqual(900);

    for (let i = 0; i < 6; i += 1) {
      await page.keyboard.press('Tab');
      expect(await dialog.evaluate(node => node.contains(document.activeElement))).toBe(true);
    }
    await page.keyboard.press('Escape');
    await expect(compare).toBeFocused();
  });

  test('dialogs and buttons keep keys from the page behind them', async ({ page }) => {
    await page.locator('tbody tr').nth(2).click();
    const selected = page.locator('tbody tr').nth(2);
    await page.locator('tbody tr').nth(0).getByRole('checkbox').check();
    await page.locator('tbody tr').nth(1).getByRole('checkbox').check();

    // Space presses the focused button instead of pausing live refresh.
    await page.getByRole('button', { name: 'Compare' }).focus();
    await page.keyboard.press('Space');
    const dialog = page.getByRole('dialog', { name: 'Compare sessions' });
    await expect(dialog).toBeVisible();
    await dialog.getByRole('button', { name: 'Close' }).focus();
    await page.keyboard.press('ArrowUp');
    await expect(selected).toHaveClass(/selected/);
    await page.keyboard.press('Escape');
    await expect(dialog).toHaveCount(0);
    await expect(selected).toHaveClass(/selected/);
    await expect(page.getByRole('button', { name: 'Pause live refresh' })).toBeVisible();
  });

  test('a request without a body does not claim to have lost one', async ({ page, request }) => {
    const session = { ...sampleSession({ id: 'plain', host: 'everyday.example.com' }), tags: ['response-cut'] };
    await request.post('/admin/sessions/import', { data: { sessions: [session], merge: false } });
    await page.reload();
    await page.locator('tbody tr').first().click();
    await page.locator('.detail-tabs button', { hasText: 'Request' }).click();
    await expect(page.locator('.detail-panel')).toContainText('(no request body)');
  });

  test('lists have a header row', async ({ page }) => {
    for (const [name, columns] of [['Mock Server', 7], ['Webhooks', 6], ['DNS Override', 4]]) {
      await gotoRail(page, name);
      const cells = page.locator('.rule-head > div');
      await expect(cells).toHaveCount(columns);
      const boxes = await Promise.all((await cells.all()).map(box));
      const [first, ...others] = boxes.map(({ y, height }) => y + height / 2);
      for (const middle of others) expect(middle, name).toBeCloseTo(first, 0);
    }
  });

  test('there is a raw view only where something is hidden', async ({ page, request }) => {
    const views = page.locator('.detail-panel .segctl');
    await page.locator('tbody tr').first().click();
    await page.locator('.detail-tabs button', { hasText: 'Request' }).click();
    await expect(page.locator('.detail-panel')).toContainText('field1');
    await expect(views).toHaveCount(0);
    await expect(page.getByTitle(/Copy raw/)).toHaveCount(0);
    await expect(page.locator('.detail-panel')).not.toContainText('(redacted)');

    const secret = sampleSession({ id: 'secret', host: 'everyday.example.com', requestBody: '{"password":"hunter2"}' });
    await request.post('/admin/sessions/import', { data: { sessions: [secret], merge: false } });
    await page.reload();
    await page.locator('tbody tr').first().click();
    await expect(views).toHaveText('RedactedRaw');
  });

  test('the waterfall shows the times that were measured', async ({ page, request }) => {
    const session = sampleSession({ id: 'timed', host: 'everyday.example.com' });
    session.metrics = { ...session.metrics, latency_ms: 40, ttfb_ms: 0, body_ms: 40, dns_ms: null, tcp_connect_ms: null, tls_ms: null };
    await request.post('/admin/sessions/import', { data: { sessions: [session], merge: false } });
    await page.reload();
    const bar = page.locator('tbody .waterfall');
    await expect(bar.locator('.seg')).toHaveClass('seg body');
    await expect(bar.locator('.seg')).toHaveCSS('width', await bar.evaluate(e => getComputedStyle(e).width));
  });

  test('a click on a page that is still loading is not undone', async ({ page }) => {
    await page.route('**/admin/workspace', async route => {
      await new Promise(resolve => setTimeout(resolve, 1000));
      await route.continue();
    });
    await page.reload();
    await page.getByRole('button', { name: 'Root CA', exact: true }).click();
    await page.waitForTimeout(1500);
    await expect(page.getByRole('heading', { name: 'Root CA', exact: true })).toBeVisible();
  });

  test('the Root CA page says where the QR code leads', async ({ page, request }) => {
    const info = await (await request.get('/admin/setup/network-info')).json();
    for (const lan_listening of [true, false]) {
      await page.route('**/admin/setup/network-info', route => route.fulfill({ json: { ...info, lan_listening } }));
      await page.reload();
      await gotoRail(page, 'Root CA');
      const qr = page.getByAltText('QR code linking to the oproxy Root CA download');
      await expect(page.getByText('so a phone cannot reach it')).toHaveCount(lan_listening ? 0 : 1);
      await expect(qr).toHaveCount(lan_listening ? 1 : 0);
      await expect(page.getByText(info.ca_url, { exact: true })).toHaveCount(lan_listening ? 1 : 0);
    }
  });

  test('details show only what was captured', async ({ page }) => {
    await page.locator('tbody tr').first().click();
    await expect(page.locator('.detail-panel')).toContainText('Request URL');
    await expect(page.locator('.detail-panel')).not.toContainText('Referrer Policy');
  });
});
