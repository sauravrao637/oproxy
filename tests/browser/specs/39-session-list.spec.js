// @ts-check
const http = require('node:http');
const net = require('node:net');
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

  test('marks whatever rules did, and keeps the marks in view', async ({ page, request }) => {
    const tags = { 'map-remote': 'Map Remote', 'map-local': 'Map Local', 'dns-override': 'DNS', lua: 'Lua', edited: 'Edited', 'access-blocked': 'Blocked', mitm: 'MITM' };
    for (const tag of Object.keys(tags)) {
      const session = sampleSession({ id: tag, uri: `http://a.test/${tag}?${'long='.repeat(60)}` });
      await importSession(request, { ...session, tags: [tag] }, true);
    }
    await page.goto('/');
    await expect(rows(page)).toHaveCount(Object.keys(tags).length);
    for (const [tag, label] of Object.entries(tags)) {
      const cell = page.locator('.cell-path', { has: page.locator(`.tag-badge.${tag}`) });
      await expect(cell.locator('.tag-badge')).toHaveText(label);
      const [outer, badge] = await Promise.all([cell, cell.locator('.tag-badge')].map(one => one.boundingBox()));
      expect(badge.x + badge.width).toBeLessThanOrEqual(outer.x + outer.width);
    }
  });

  test('columns make room when the details are open', async ({ page, request }) => {
    const metrics = { latency_ms: 1, request_size_bytes: 1, response_size_bytes: 1_047_000, status_code: 200, ttfb_ms: 1, body_ms: 0 };
    await load(request, [{ id: 'a', uri: 'http://a.test/a', metrics, protocol: 'HTTP/1.1' }]);
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto('/');
    await expect(page.locator('.detail-panel')).toHaveCount(0);
    const width = () => page.locator('tbody .cell-path').evaluate(el => el.clientWidth);
    expect(await width()).toBeGreaterThan(250);
    await expect(page.locator('thead')).toContainText('WATERFALL');
    const fits = () => page.locator('.table-wrap').evaluate(el => el.scrollWidth <= el.clientWidth);
    expect(await fits()).toBe(true);
    await rows(page).click();
    await expect(page.locator('.detail-panel')).toBeVisible();
    await expect(page.locator('thead')).not.toContainText('WATERFALL');
    await expect.poll(fits).toBe(true);
    await expect(page.locator('thead')).toContainText(/SIZE.*TIME/);
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.reload();
    await rows(page).click();
    await expect(page.locator('.detail-panel')).toBeVisible();
    await expect.poll(fits).toBe(true);
    // A longer list has a scroll bar at its side, which tests do not show.
    const spare = () => page.locator('.table-wrap').evaluate(el => el.clientWidth - parseFloat(el.querySelector('table').style.minWidth));
    await expect.poll(spare).toBeGreaterThanOrEqual(12);
    const box = page.locator('tbody .cell-check');
    expect(await box.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  });

  test('columns are wide enough for what they show, in any font', async ({ page, request }) => {
    const metrics = { latency_ms: 59_990, request_size_bytes: 1, response_size_bytes: 1_047_000, status_code: 200, ttfb_ms: 1, body_ms: 0 };
    await load(request, [
      { id: 'a', uri: 'https://a.test/a', method: 'OPTIONS', metrics, protocol: 'HTTP/1.1' },
      { id: 'b', uri: 'http://a.test/b', method: 'CONNECT', metrics: { ...metrics, latency_ms: 999 }, protocol: 'SOCKS5' },
    ]);
    await page.setViewportSize({ width: 1920, height: 900 });
    await page.goto('/');
    // As wide as JetBrains Mono, which few have. What browsers use instead may be narrower.
    await page.addStyleTag({ content: ':root { --font-mono: "Courier New", monospace !important; }' });
    await expect(page.locator('thead')).toContainText('SOURCE');
    await expect(rows(page)).toHaveCount(2);
    const cut = await page.locator('.t').evaluate(table => [...table.querySelectorAll('tbody td')]
      .filter(cell => cell.scrollWidth > cell.clientWidth)
      .map(cell => `${cell.textContent}: ${cell.scrollWidth} > ${cell.clientWidth}`));
    expect(cut).toEqual([]);
  });

  test('the focus follows the selection', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/a', timestamp: '2026-01-01T00:00:02Z' }, { id: 'b', uri: 'http://a.test/b', timestamp: '2026-01-01T00:00:01Z' }]);
    await page.goto('/');
    await rows(page).first().click();
    await page.keyboard.press('ArrowDown');
    await expect(rows(page).nth(1)).toHaveClass(/selected/);
    await expect(rows(page).nth(1)).toBeFocused();
  });

  test('a reply that broke off is no success', async ({ page, request, baseURL }) => {
    const server = net.createServer(socket => {
      socket.on('error', () => {});
      socket.once('data', () => socket.end('HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npartial'));
    });
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    try {
      const host = `127.0.0.1:${server.address().port}`;
      const { hostname, port } = new URL(baseURL);
      const ask = path => new Promise(resolve => http.get({ hostname, port, path: `http://${host}${path}`, headers: { host } },
        reply => reply.resume().on('error', resolve).on('close', resolve)));
      await ask('/broken');
      await page.goto('/');
      const status = rows(page).locator('.cell-status');
      await expect(status).toHaveText('200 ✕');
      await expect(status).toHaveAttribute('data-c', '5');
      await expect(status).toHaveAttribute('title', /broke off/);
      await rows(page).click();
      await expect(page.locator('.detail-panel .kv')).toContainText(/Failure.*broke off/);

      const actions = [{ type: 'set_status', code: 203 }];
      await request.post('/admin/rule-sets', { data: { id: '', name: 'status', enabled: true, location: { path: '/renamed', mode: 'glob', methods: [] }, actions } });
      await ask('/renamed');
      await expect(rows(page).filter({ hasText: '/renamed' }).locator('.cell-status')).toHaveText('203 ✕');
    } finally {
      await new Promise(resolve => server.close(resolve));
    }
  });

  test('a full list takes new sessions without loading everything again', async ({ page, request }) => {
    const { max_sessions: most } = await (await request.get('/admin/config')).json();
    const sessions = Array.from({ length: most }, (_, i) => sampleSession({ id: `s${i}`, uri: `http://a.test/${i}`, timestamp: new Date(Date.UTC(2026, 0, 1) + i).toISOString() }));
    expect((await request.post('/admin/sessions/import', { data: { sessions, merge: false } })).ok()).toBeTruthy();
    await page.goto('/');
    await expect(total(page)).toHaveText(`${most} / ${most}`, { timeout: 15000 });
    await page.waitForTimeout(2500);
    let whole = 0;
    page.on('request', call => { if (/\/api\/sessions\?(?!.*since=)/.test(call.url())) whole += 1; });
    await withServer((_, res) => res.end('ok'), async port => {
      for (const name of ['one', 'two', 'three']) {
        await request.post('/admin/forward', { data: { method: 'GET', url: `http://127.0.0.1:${port}/${name}`, headers: {} } });
        await expect(rows(page).first()).toContainText(`/${name}`);
      }
    });
    await expect(total(page)).toHaveText(`${most} / ${most}`);
    expect(whole).toBe(0);
    await request.delete('/admin/sessions');
  });

  test('the details close when their session makes room for newer ones', async ({ page, request }) => {
    await load(request, [{ id: 'a', uri: 'http://a.test/a' }, { id: 'b', uri: 'http://a.test/b' }]);
    await page.goto('/');
    await rows(page).filter({ hasText: '/a' }).last().click();
    await expect(page.locator('.detail-panel')).toContainText('/a');
    let asked = 0;
    await page.route('**/api/sessions/a', route => { asked += 1; return route.fulfill({ status: 404 }); });
    await page.route(/api\/sessions\?.*since=/, async route => {
      const response = await route.fetch();
      const list = await response.json();
      await route.fulfill({ response, json: { ...list, not_matching: ['a'], total: list.total - 1 } });
    });
    await request.post('/admin/forward', { data: { method: 'GET', url: 'http://127.0.0.1:9/', headers: {} } });
    await expect(page.locator('.detail-panel')).toHaveCount(0);
    await expect(page.locator('.ui-toast')).toContainText('no longer exists');
    await page.waitForTimeout(3500);
    expect(asked).toBeLessThanOrEqual(2);
  });

  test('clearing says what is still running', async ({ page, request, baseURL }) => {
    const held = [];
    await withServer((_, res) => { res.writeHead(200, { 'content-type': 'text/event-stream' }); res.write('data: 1\n\n'); held.push(res); }, async port => {
      const { hostname, port: proxy } = new URL(baseURL);
      const call = http.get({ hostname, port: proxy, path: `http://127.0.0.1:${port}/live`, headers: { host: `127.0.0.1:${port}` } }, reply => reply.resume());
      call.on('error', () => {});
      await page.goto('/');
      await expect(rows(page)).toHaveCount(1);
      await page.getByRole('button', { name: 'Clear all sessions' }).click();
      await expect(page.getByRole('alertdialog')).toContainText('1 request still running will go on, but no longer show here');
      call.destroy();
    });
  });

  test('a replay says that it ran', async ({ page, request }) => {
    await withServer((_, res) => res.end('ok'), async port => {
      await load(request, [{ id: 'a', uri: `http://127.0.0.1:${port}/again`, host: `127.0.0.1:${port}` }]);
      await page.goto('/');
      await rows(page).click();
      await page.getByTitle('Replay this request').click();
      await expect(page.getByRole('status')).toHaveText('Replayed. The new session is in the list.');
      await expect(rows(page)).toHaveCount(2);
    });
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
