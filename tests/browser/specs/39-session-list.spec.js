// @ts-check
const { test, expect } = require('@playwright/test');
const { importSession, resetWorkspace, sampleSession, withServer } = require('./helpers');

const rows = page => page.locator('.list-panel tbody tr');
const total = page => page.locator('.filter-bar .filter-label').last();

test.describe('Session list', () => {
  test.beforeEach(async ({ request }) => {
    await request.delete('/admin/sessions');
    await resetWorkspace(request);
  });
  test.afterEach(async ({ request }) => { await resetWorkspace(request); });

  const load = async (request, sessions) => {
    for (const session of sessions) await importSession(request, sampleSession(session), true);
  };

  test('lists every method, and Other finds the rare ones', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/a' }, { id: 'b', method: 'PROPFIND', uri: 'http://a.test/b' }]);
    await page.goto('/');
    await expect(rows(page)).toHaveCount(2);
    await page.getByRole('button', { name: 'Other', exact: true }).click();
    await expect(rows(page)).toHaveCount(1);
    await expect(rows(page)).toContainText('PROPFIND');
  });

  test('searches by what a row shows', async ({ page, request }) => {
    await load(request, [
      { id: 'a', uri: 'https://api.test/users', host: 'api.test', status: 404 },
      { id: 'b', method: 'POST', uri: 'http://web.test/login', host: 'web.test' },
    ]);
    await page.goto('/');
    await expect(rows(page)).toHaveCount(2);
    const search = page.getByLabel('Filter requests');
    for (const [query, path] of [['404', '/users'], ['post', '/login'], ['Status:4xx', '/users'], ['HOST:web', '/login']]) {
      await search.fill(query);
      await expect(rows(page)).toHaveCount(1);
      await expect(rows(page)).toContainText(path);
    }
    await expect(total(page)).toHaveText('1 / 2');
    await page.getByRole('button', { name: 'Toggle regex search' }).click();
    const regex = page.getByLabel('Regex filter requests');
    await regex.fill('(');
    await expect(regex).toHaveAttribute('aria-invalid', 'true');
    await expect(page.locator('.list-panel .empty')).toContainText('not a valid regex');
    await regex.fill('^post .*login');
    await expect(rows(page)).toHaveCount(1);
  });

  test('counts and the empty hint follow every filter, and it can be cleared', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/a', host: 'a.test' }, { id: 'b', uri: 'http://b.test/b', host: 'b.test' }]);
    await page.goto('/');
    await expect(total(page)).toHaveText('2 / 2');
    await page.locator('.filter-bar button[title="gRPC"]').click();
    await expect(total(page)).toHaveText('0 / 2');
    await page.getByRole('button', { name: 'Clear filters' }).click();
    await expect(total(page)).toHaveText('2 / 2');

    await page.getByRole('button', { name: 'Open focus host menu' }).click();
    await page.locator('.host-menu .item', { hasText: 'a.test' }).click();
    await expect(rows(page)).toHaveCount(1);
    await page.getByRole('button', { name: 'Open focus host menu' }).click();
    await expect(page.locator('.host-menu .item', { hasText: 'b.test' })).toBeVisible();
    await expect(page.locator('.statusbar')).toContainText('2xx2');
  });

  test('a session leaves the list when it stops matching', async ({ page, request }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'no reply', exact: true }).click();
    await expect(page.locator('.list-panel .empty')).toBeVisible();
    let arrived;
    const waiting = new Promise(resolve => { arrived = resolve; });
    await withServer((_, reply) => arrived(reply), async port => {
      const sent = request.post('/admin/forward', { data: { method: 'GET', url: `http://127.0.0.1:${port}/`, headers: {}, body: '' } });
      await expect(rows(page)).toHaveCount(1);
      (await waiting).end();
      await sent;
      await expect(rows(page)).toHaveCount(0);
    });
    await expect(total(page)).toHaveText('0 / 1');
  });

  test('new sessions show up whatever the clock of the browser says', async ({ page, request }) => {
    await page.addInitScript(() => {
      const now = Date.now;
      Date.now = () => now() + 3600_000;
      const RealDate = Date;
      // @ts-ignore
      window.Date = class extends RealDate { constructor(...args) { super(...(args.length ? args : [RealDate.now()])); } };
    });
    await page.goto('/');
    await expect(page.locator('.list-panel .empty')).toContainText('No sessions captured');
    await request.post('/admin/forward', { data: { method: 'GET', url: 'http://127.0.0.1:9/late', headers: {}, body: '' } });
    await expect(rows(page)).toHaveCount(1);
  });

  test('closed details stay closed', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/a' }]);
    await page.goto('/');
    await rows(page).first().click();
    await expect(page.locator('.detail-tabs')).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.locator('.detail-tabs')).toBeHidden();
    await load(request, [{ id: 'b', uri: 'http://a.test/b' }]);
    await expect(rows(page)).toHaveCount(2);
    await page.waitForTimeout(600);
    await expect(page.locator('.detail-tabs')).toBeHidden();
  });

  test('two tabs keep their own filters', async ({ page, context, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/one' }, { id: 'b', uri: 'http://a.test/two' }]);
    await page.goto('/');
    const other = await context.newPage();
    await other.goto('/');
    for (const tab of [page, other]) await expect(rows(tab)).toHaveCount(2);
    await page.getByLabel('Filter requests').fill('one');
    await expect(rows(page)).toHaveCount(1);
    await other.getByLabel('Filter requests').fill('two');
    await expect(rows(other)).toHaveCount(1);
    await expect(rows(other)).toContainText('/two');
    await other.waitForTimeout(500);
    await expect(rows(page)).toContainText('/one');
    await expect(other.getByLabel('Filter requests')).toHaveValue('two');
  });

  test('sorts by the size and content that are shown', async ({ page, request }) => {
    const metrics = (request_size_bytes, response_size_bytes) => ({ latency_ms: 1, request_size_bytes, response_size_bytes, status_code: 200, ttfb_ms: 1, body_ms: 0 });
    await load(request, [
      { id: 'big', uri: 'http://a.test/big', metrics: metrics(1, 900), responseHeaders: { 'content-type': 'text/html' } },
      { id: 'small', uri: 'http://a.test/small', metrics: metrics(500, 10), responseHeaders: { 'content-type': 'image/png' } },
      { id: 'middle', uri: 'http://a.test/middle', metrics: metrics(2, 90), responseHeaders: { 'content-type': 'text/css' } },
    ]);
    await page.goto('/');
    const order = async (header, expected) => {
      await page.locator('thead th', { hasText: header }).click({ position: { x: 5, y: 5 } });
      await expect(page.locator('tbody .cell-path')).toHaveText(expected);
    };
    await order('SIZE', [/small/, /middle/, /big/]);
    await order('SIZE', [/big/, /middle/, /small/]);
    await order('CONTENT', [/middle/, /big/, /small/]);
    await page.getByRole('button', { name: 'Show the newest first again' }).click();
    await expect(page.locator('thead th[aria-sort="descending"]')).toContainText('WHEN');
  });

  test('the structure view works with the keyboard', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/' }, { id: 'b', uri: 'http://a.test/api/users' }, { id: 'c', uri: 'http://a.test/api/posts' }]);
    await page.goto('/');
    await page.getByRole('button', { name: 'Structure' }).click();
    const tree = page.getByRole('tree');
    await expect(tree.getByRole('treeitem')).toHaveCount(3);
    await expect(tree).not.toContainText('//');
    await tree.getByRole('treeitem', { name: /\/api/ }).focus();
    await page.keyboard.press('ArrowRight');
    await tree.getByRole('treeitem', { name: /posts/ }).focus();
    await page.keyboard.press('ArrowLeft');
    await expect(tree.getByRole('treeitem', { name: /\/api \d/ })).toBeFocused();
    await tree.getByRole('treeitem', { name: /users/ }).focus();
    await page.keyboard.press('Enter');
    await expect(page.locator('.detail-tabs')).toBeVisible();
  });

  test('hosts can be focused however they are written', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://Api.Example.test/a', host: 'Api.Example.test' }, { id: 'b', uri: 'http://b.test/b', host: 'b.test' }]);
    await page.goto('/');
    await expect(rows(page)).toHaveCount(2);
    await page.getByRole('button', { name: 'Open focus host menu' }).click();
    await page.locator('.host-menu .item', { hasText: /api\.example/i }).click();
    await expect(rows(page)).toHaveCount(1);
  });

  test('the server sorts, as the list may not hold everything', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/a' }]);
    await page.goto('/');
    await expect(rows(page)).toHaveCount(1);
    const sorted = page.waitForRequest(/sort_key=ts&sort_dir=asc/);
    await page.locator('thead th', { hasText: 'WHEN' }).click({ position: { x: 5, y: 5 } });
    await sorted;
  });

  test('open details follow a change that makes the whole list load again', async ({ page, request }) => {
    // As if older sessions had made room for new ones.
    await page.route(/api\/sessions\?.*since=/, async route => {
      const response = await route.fetch();
      await route.fulfill({ response, json: { ...await response.json(), total: 0 } });
    });
    let arrived;
    const waiting = new Promise(resolve => { arrived = resolve; });
    await withServer((_, reply) => arrived(reply), async port => {
      const sent = request.post('/admin/forward', { data: { method: 'GET', url: `http://127.0.0.1:${port}/slow`, headers: {}, body: '' } });
      const reply = await waiting;
      await page.goto('/');
      await rows(page).first().click();
      await expect(page.locator('.detail-panel')).toContainText(/pending/i);
      reply.end('finished');
      await sent;
      await expect(rows(page)).toContainText('200');
      await expect(page.locator('.detail-panel')).not.toContainText(/pending/i);
    });
  });

  test('steady traffic shows while it flows', async ({ page, request }) => {
    await page.goto('/');
    await expect(page.locator('.list-panel .empty')).toContainText('No sessions captured');
    await withServer((_, reply) => reply.end('ok'), async port => {
      let flows = true;
      const send = async () => {
        while (flows) {
          await request.post('/admin/forward', { data: { method: 'GET', url: `http://127.0.0.1:${port}/busy`, headers: {} } });
        }
      };
      const traffic = Promise.all([send(), send()]);
      try {
        await expect(rows(page).first()).toBeVisible();
        const shown = await total(page).innerText();
        await expect(total(page)).not.toHaveText(shown, { timeout: 3000 });
      } finally {
        flows = false;
        await traffic;
      }
    });
  });

  for (const [what, change] of [
    ['request', (request, i) => withServer((_, reply) => reply.end('ok'), port =>
      request.post('/admin/forward', { data: { method: 'GET', url: `http://127.0.0.1:${port}/${i}`, headers: {} } }))],
    ['import', (request, i) => importSession(request, sampleSession({ id: `s${i}`, uri: `http://a.test/${i}` }), true)],
  ]) test(`a slow list is not asked for once per ${what}`, async ({ page, request }) => {
    await page.goto('/');
    await page.waitForTimeout(500);
    let asked = 0;
    let release;
    const slow = new Promise(resolve => { release = resolve; });
    await page.route(/api\/sessions\?/, async route => {
      asked += 1;
      if (asked === 1) await slow;
      await route.continue();
    });
    for (let i = 0; i < 6; i++) {
      await change(request, i);
      // Longer than changes are collected.
      await page.waitForTimeout(250);
    }
    expect(asked).toBe(1);
    release();
    await expect(rows(page)).toHaveCount(6);
    await page.waitForTimeout(500);
    // The one that waited, and maybe one for what came in the meantime.
    expect(asked).toBeLessThanOrEqual(3);
  });

  test('sessions that oproxy no longer has leave the list', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/a' }]);
    await page.goto('/');
    await expect(rows(page)).toHaveCount(1);
    // As after a restart, of which no event tells.
    await page.route(/api\/sessions\?/, async route => {
      const response = await route.fetch();
      await route.fulfill({ response, json: { ...await response.json(), sessions: [], total: 0 } });
    });
    await request.post('/admin/forward', { data: { method: 'GET', url: 'http://127.0.0.1:9/', headers: {} } });
    await expect(rows(page)).toHaveCount(0);
  });

  test('a request that will not get a reply is not pending', async ({ page, request }) => {
    const blocked = sampleSession({ id: 'a', uri: 'http://a.test/blocked' });
    blocked.response.status = blocked.metrics.status_code = 0;
    await importSession(request, blocked);
    await page.goto('/');
    await page.getByRole('button', { name: 'no reply', exact: true }).click();
    await expect(rows(page)).toHaveCount(1);
    await expect(page.locator('.list-panel')).not.toContainText(/pending/i);
    await rows(page).click();
    await expect(page.locator('.detail-panel')).toContainText('/blocked');
    await expect(page.locator('.detail-panel')).not.toContainText(/pending/i);
  });

  test('the SOCKS filter and the MITM badge say how a request arrived', async ({ page, request }) => {
    await request.post('/admin/sessions/import', { data: { sessions: [
      { ...sampleSession({ id: 'a', uri: 'http://a.test/socks' }), tags: ['socks5'] },
      { ...sampleSession({ id: 'b', uri: 'https://a.test/read' }), tags: ['mitm'] },
      sampleSession({ id: 'c', uri: 'https://a.test/composed' }),
    ] } });
    await page.goto('/');
    await expect(rows(page)).toHaveCount(3);
    await expect(rows(page).filter({ hasText: 'MITM' })).toHaveCount(1);
    await expect(rows(page).filter({ hasText: 'MITM' })).toContainText('/read');
    await page.getByRole('button', { name: 'SOCKS', exact: true }).click();
    await expect(rows(page)).toHaveCount(1);
    await expect(rows(page)).toContainText('/socks');
  });
});
