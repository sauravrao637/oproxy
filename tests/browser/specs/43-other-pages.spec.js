// @ts-check
const http = require('node:http');
const { test, expect } = require('@playwright/test');
const { gotoRail, withServer } = require('./helpers');

const save = page => page.getByRole('button', { name: 'Save', exact: true }).click();
const send = (baseURL, target) => new Promise((resolve, reject) => {
  const { hostname, port } = new URL(baseURL);
  http.get({ hostname, port, path: target, headers: { host: new URL(target).host } },
    reply => reply.resume().on('end', () => resolve(reply.statusCode))).on('error', reject);
});

test.describe('DNS Override page', () => {
  test.afterEach(async ({ request }) => {
    for (const host of ['one.test', 'two.test']) await request.delete(`/admin/dns/${host}`);
  });

  test('says what is wrong, keeps what was typed, and never overwrites another entry', async ({ page, request }) => {
    await request.put('/admin/dns/one.test', { data: { ip: '10.0.0.1' } });
    await gotoRail(page, 'DNS Override');
    await page.getByRole('button', { name: /Add override/ }).click();
    const host = page.locator('[name="host"]');
    const address = page.locator('[name="ip"]');
    await expect(host).toHaveValue('');

    await host.fill('*.two.test');
    await address.fill('10.0.0.2');
    await save(page);
    await expect(page.getByText(/wildcards do not work here/)).toBeVisible();
    await host.fill('ONE.test');
    await save(page);
    await expect(page.getByText('one.test already has an override')).toBeVisible();
    await host.fill('Two.test');
    await address.fill('999.1.1.1');
    await save(page);
    await expect(page.getByText(/neither an IP address nor a host name/)).toBeVisible();
    await address.fill('10.0.0.2');
    await save(page);
    await expect(host).toBeHidden();
    const overrides = await (await request.get('/admin/dns')).json();
    expect(overrides).toMatchObject({ 'one.test': '10.0.0.1', 'two.test': '10.0.0.2' });
  });

  test('a host can be renamed', async ({ page, request }) => {
    await request.put('/admin/dns/one.test', { data: { ip: '10.0.0.1', enabled: false } });
    await gotoRail(page, 'DNS Override');
    await page.getByRole('button', { name: 'Edit DNS override one.test' }).click();
    await page.locator('[name="host"]').fill('two.test');
    await save(page);
    await expect(page.locator('.rule-row', { hasText: 'two.test' })).toBeVisible();
    const overrides = await (await request.get('/admin/dns')).json();
    expect(overrides['one.test']).toBeUndefined();
    expect(overrides['two.test']).toEqual({ ip: '10.0.0.1', enabled: false });
  });

  test('a rename that fails halfway can be tried again', async ({ page, request }) => {
    await request.put('/admin/dns/one.test', { data: { ip: '10.0.0.1' } });
    await gotoRail(page, 'DNS Override');
    await page.getByRole('button', { name: 'Edit DNS override one.test' }).click();
    await page.locator('[name="host"]').fill('two.test');
    await page.route('**/admin/dns/one.test', route => (route.request().method() === 'DELETE' ? route.fulfill({ status: 500, body: 'disk full' }) : route.continue()));
    await save(page);
    await expect(page.getByText('disk full')).toBeVisible();
    await page.unroute('**/admin/dns/one.test');
    await save(page);
    await expect(page.locator('[name="host"]')).toBeHidden();
    const overrides = await (await request.get('/admin/dns')).json();
    expect(overrides['one.test']).toBeUndefined();
    expect(overrides['two.test']).toBe('10.0.0.1');
  });

  test('a host may have any name', async ({ page, request }) => {
    await gotoRail(page, 'DNS Override');
    await page.getByRole('button', { name: /Add override/ }).click();
    await page.locator('[name="host"]').fill('constructor');
    await page.locator('[name="ip"]').fill('10.0.0.1');
    await save(page);
    await expect(page.locator('[name="host"]')).toBeHidden();
    expect((await request.delete('/admin/dns/constructor')).ok()).toBeTruthy();
  });
});

// Every list, with a field that someone else changes while this page shows the old one.
for (const [name, heading, url, rule, edited] of [
  ['Rules', 'Rules', '/admin/rule-sets', { name: 'shared', actions: [{ type: 'set_status', code: 418 }] }, { actions: [{ type: 'set_status', code: 503 }] }],
  ['Breakpoints', 'Breakpoints', '/admin/breakpoints', { bp_type: 'Request' }, { bp_type: 'Response' }],
  ['Mock Server', 'Mock Server', '/admin/mock/rules', { name: 'shared', responses: [{ status: 200, headers: {}, body: 'ok' }] }, { name: 'shared, renamed' }],
  ['Lua Scripts', 'Lua scripts', '/admin/scripts', { name: 'shared', code: '-- old' }, { code: '-- new' }],
  ['Webhooks', 'Webhooks', '/admin/webhooks', { url: 'http://hooks.test/', events: ['request_captured'] }, { events: ['response_captured'] }],
]) {
  test(`${name}: a switch keeps what another tab changed, and shows it`, async ({ page, request }) => {
    const location = { host: 'shared.test', path: '/shared', mode: 'glob', methods: [] };
    const created = await (await request.post(url, { data: { id: '', enabled: false, location, ...rule } })).json();
    const saved = async () => (await (await request.get(url)).json()).find(one => one.id === created.id);
    try {
      await gotoRail(page, name, heading);
      const row = page.locator('.rule-row, .script-item', { hasText: /shared|hooks\.test/ });
      await expect(row).toBeVisible();
      await request.put(`${url}/${created.id}`, { data: { ...await saved(), ...edited } });
      await row.locator('.toggle').click();
      await expect.poll(saved).toMatchObject({ ...edited, enabled: true });

      await request.delete(`${url}/${created.id}`);
      await expect(row).toBeHidden();
    } finally {
      await request.delete(`${url}/${created.id}`);
    }
  });
}

test.describe('Capture Filter page', () => {
  const filter = (request, data) => request.post('/admin/capture-filter', { data });
  test.afterEach(async ({ request }) => { await filter(request, { mode: 'disabled', hosts: [] }); });

  test('adding a host keeps what another tab added', async ({ page, request }) => {
    await filter(request, { mode: 'allowlist', hosts: [] });
    await gotoRail(page, 'Capture Filter');
    await expect(page.getByText('0 patterns ·')).toBeVisible();
    await filter(request, { mode: 'denylist', hosts: ['theirs.test'] });
    const pattern = page.getByLabel('Capture filter host pattern');
    await pattern.fill('mine.test');
    await pattern.press('Enter');
    await expect.poll(async () => (await request.get('/admin/capture-filter')).json())
      .toMatchObject({ mode: 'denylist', hosts: ['theirs.test', 'mine.test'] });
  });

  test('warns about what an allowlist leaves out, on every page', async ({ page, request }) => {
    await filter(request, { mode: 'disabled', hosts: ['left.over'] });
    await gotoRail(page, 'Capture Filter');
    await page.getByRole('button', { name: 'Allowlist' }).click();
    await expect(page.locator('.warn-strip')).toHaveText('Only traffic to left.over is recorded.');
    await expect(page.getByText('1 pattern ·')).toBeVisible();

    const pattern = page.getByLabel('Capture filter host pattern');
    await pattern.fill('LEFT.over');
    await pattern.press('Enter');
    await expect(page.getByText('LEFT.over is in the list already')).toBeVisible();
    await page.getByLabel('Remove capture filter host left.over').click();
    await expect(page.getByText('Nothing is recorded, because the list is empty.')).toBeVisible();

    await page.getByRole('button', { name: 'Sessions', exact: true }).click();
    await page.getByTitle(/Some hosts are not recorded/).click();
    await expect(page.getByRole('heading', { name: 'Capture Filter' })).toBeVisible();
  });
});

test('Webhooks show how their last call went', async ({ page, request, baseURL }) => {
  let answer = 204;
  const receiver = (req, res) => {
    res.writeHead(req.method === 'POST' ? answer : 200);
    res.end();
  };
  await withServer(receiver, async port => {
    await gotoRail(page, 'Webhooks');
    await page.getByRole('button', { name: /Add webhook/ }).click();
    await expect(page.locator('[name="url"]')).toHaveValue('');
    await page.locator('[name="name"]').fill('Answers');
    await page.locator('[name="url"]').fill('nowhere');
    await save(page);
    await expect(page.getByText(/invalid webhook URL/)).toBeVisible();
    await page.locator('[name="url"]').fill(`http://127.0.0.1:${port}/hook`);
    await save(page);
    const row = page.locator('.rule-row', { hasText: 'Answers' });
    try {
      await expect(row).toContainText('Never');
      await send(baseURL, `http://127.0.0.1:${port}/`);
      await expect(row).toContainText('204');
      answer = 500;
      await send(baseURL, `http://127.0.0.1:${port}/`);
      await expect(row).toContainText('500');
    } finally {
      for (const hook of await (await request.get('/admin/webhooks')).json()) {
        if (hook.name === 'Answers') await request.delete(`/admin/webhooks/${hook.id}`);
      }
    }
  });
});

test('Settings hide the password of the upstream proxy and keep it', async ({ page, request }) => {
  const proxy = data => request.post('/admin/upstream-proxy', { data: { upstream_proxy: data } });
  await proxy('http://user:s3cret@proxy.test:3128');
  try {
    await gotoRail(page, 'Settings');
    await expect(page.getByText('http://user:•••@proxy.test:3128')).toBeVisible();
    await page.locator('.insp-card', { hasText: 'Upstream proxy' }).getByRole('button', { name: 'Edit' }).click();
    const url = page.getByRole('textbox', { name: 'Upstream proxy URL' });
    await expect(url).toHaveValue('http://user:•••@proxy.test:3128');
    await url.fill('http://user:•••@other.test:3128');
    await save(page);
    await expect(page.getByText('http://user:•••@other.test:3128')).toBeVisible();
    const { upstream_proxy } = await (await request.get('/admin/upstream-proxy')).json();
    expect(upstream_proxy).toBe('http://user:s3cret@other.test:3128');
  } finally {
    await proxy(null);
  }
});

test('Settings can allow private addresses when others may sign in', async ({ page, request }) => {
  await gotoRail(page, 'Settings');
  const card = page.locator('.insp-card', { hasText: 'Private addresses' });
  const allow = card.getByRole('button', { name: 'Allow private addresses' });
  await expect(card).toContainText('only this machine');
  await expect(allow).toHaveCount(0);

  const config = await (await request.get('/admin/config')).json();
  const changes = [];
  await page.route('**/admin/config', route => route.fulfill({
    json: { ...config, allow_remote_admin: true, allow_private_admin_egress: false, ...changes.at(-1) },
  }));
  await page.route('**/admin/config/reload', route => {
    changes.push(route.request().postDataJSON());
    return route.fulfill({ json: {} });
  });
  await gotoRail(page, 'Settings');
  await expect(allow).toHaveAttribute('aria-pressed', 'false');
  await allow.click();
  await expect(allow).toHaveAttribute('aria-pressed', 'true');
  expect(changes).toEqual([{ allow_private_admin_egress: true }]);
});

test.describe('Mocks', () => {
  let path;
  test.beforeEach(async ({ request }) => {
    const rule = await (await request.post('/admin/mock/rules', { data: {
      id: '', name: 'A mock for the shop', enabled: true, location: { host: 'shop.test', path: '/items/all', mode: 'glob' },
      responses: [{ status: 200, headers: {}, body: 'ok' }],
    } })).json();
    path = `/admin/mock/rules/${rule.id}`;
  });
  test.afterEach(async ({ request }) => { await request.delete(path); });

  test('have room for their names in a small window', async ({ page }) => {
    await page.setViewportSize({ width: 820, height: 700 });
    await gotoRail(page, 'Mock Server');
    const name = page.locator('.rule-row', { hasText: 'A mock for the shop' }).locator('.col-match').first();
    expect((await name.boundingBox())?.width).toBeGreaterThan(100);
  });

  test('count calls while you look', async ({ page, request }) => {
    await gotoRail(page, 'Mock Server');
    await expect(page.getByText('A mock for the shop')).toBeVisible();
    await expect(page.getByText('0 mock responses served')).toBeVisible();
    await request.post('/admin/forward', { data: { method: 'GET', url: 'http://shop.test/items/all', headers: {} } });
    await expect(page.getByText('1 mock responses served')).toBeVisible();
  });

  test('a late answer does not replace a newer one', async ({ page, request }) => {
    const answers = [];
    await page.route('**/admin/mock/rules', async route => {
      const response = await route.fetch();
      const isFirst = answers.length === 0;
      await new Promise(resolve => {
        answers.push(resolve);
        if (!isFirst) resolve();
      });
      await route.fulfill({ response });
    });
    await gotoRail(page, 'Mock Server');
    await expect.poll(() => answers.length).toBeGreaterThan(0);
    await request.post('/admin/forward', { data: { method: 'GET', url: 'http://shop.test/items/all', headers: {} } });
    await expect(page.getByText('1 mock responses served')).toBeVisible();
    const late = page.waitForResponse('**/admin/mock/rules');
    answers[0]();
    await late;
    await page.waitForTimeout(200);
    await expect(page.getByText('1 mock responses served')).toBeVisible();
  });
});

test('the setup guide only offers other devices an address they can reach', async ({ page, request }) => {
  const info = await (await request.get('/admin/setup/network-info')).json();
  for (const lan_listening of [true, false]) {
    const answer = { ...info, lan_ip: '192.0.2.7', ca_url: 'http://192.0.2.7:1/admin/ca', lan_ip_available: true, lan_listening };
    await page.route('**/admin/setup/network-info', route => route.fulfill({ json: answer }));
    await page.goto('/setup');
    await expect(page.locator('#lan-addr')).toHaveText(lan_listening ? /192\.0\.2\.7/ : 'not reachable');
    await expect(page.getByText('192.0.2.7')).toHaveCount(lan_listening ? await page.getByText('192.0.2.7').count() : 0);
  }
});

test('the setup guide names the address it was opened at', async ({ page, request }) => {
  const info = await (await request.get('/admin/setup/network-info')).json();
  const html = await (await request.get('/setup')).text();
  // As on the host of a container, which publishes another port.
  await page.route('http://docker.test:9000/**', route => (
    route.request().url().endsWith('/setup') ? route.fulfill({ contentType: 'text/html', body: html }) : route.fulfill({ json: info })
  ));
  await page.goto('http://docker.test:9000/setup');
  await expect(page.locator('#localhost-addr')).toHaveText('docker.test:9000');
  await expect(page.locator('#lan-addr')).toHaveText('docker.test:9000');
  for (const field of ['#ios-ip', '#and-ip']) await expect(page.locator(field)).toHaveText('docker.test');
  await expect(page.locator('#lin-ca-url')).toHaveText('http://docker.test:9000/admin/ca');
  await expect(page.locator('#cli-ca')).toHaveText('http://docker.test:9000/admin/ca');

  // Another name for this computer, which other devices cannot use.
  const reachable = { ...info, lan_ip: '192.0.2.7', lan_listening: true };
  await page.route('http://localhost.:9000/**', route => (
    route.request().url().endsWith('/setup') ? route.fulfill({ contentType: 'text/html', body: html }) : route.fulfill({ json: reachable })
  ));
  await page.goto('http://localhost.:9000/setup');
  await expect(page.locator('#localhost-addr')).toHaveText('127.0.0.1:9000');
  await expect(page.locator('#ios-ip')).toHaveText('192.0.2.7');
});

test('an address that oproxy does not have is not found', async ({ request }) => {
  const reply = await request.get('/rules');
  expect(reply.status()).toBe(404);
  expect(await reply.text()).toContain('serves nothing at /rules');
});

test('signing in comes back to the page that was open', async ({ page }) => {
  await page.route('**/admin/workspace', route => route.fulfill({ status: 401 }));
  await page.route('**/login?*', route => route.fulfill({ body: 'sign in' }));
  await page.goto('/#rules');
  await page.waitForURL(url => url.searchParams.get('next') === '/#rules');
});

test('the theme is remembered', async ({ page }) => {
  await page.goto('/');
  await page.getByLabel('Toggle theme').click();
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
  await page.reload();
  await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
});

for (const [device, width, height] of /** @type {const} */ ([['tablet', 768, 1024], ['phone', 390, 844]])) {
  test(`every page fits a ${device}`, async ({ page }) => {
    await page.setViewportSize({ width, height });
    await page.goto('/');
    const pages = page.locator('.rail-btn');
    await expect(pages.first()).toBeVisible();
    for (let i = 0; i < await pages.count(); i++) {
      await pages.nth(i).click();
      const name = await pages.nth(i).getAttribute('title');
      const wide = await page.evaluate(() => [...document.querySelectorAll('.app, .topbar, .main, .surface-head, .surface-body, .cmp > *')]
        .filter(element => element.getBoundingClientRect().right > window.innerWidth + 1).map(element => element.className));
      expect(wide, `${name}`).toEqual([]);
      const unused = await page.evaluate(() => {
        const bottom = selector => document.querySelector(selector)?.getBoundingClientRect().bottom ?? NaN;
        return document.querySelector('.surface') ? bottom('.main') - bottom('.surface') : 0;
      });
      expect(unused, `${name} uses the whole height`).toBeLessThan(2);
    }
  });
}

test('Settings name the other ports, what the time limit is for, and a version ahead of the releases', async ({ page, request }) => {
  const config = await (await request.get('/admin/config')).json();
  await page.route('**/admin/config', route => route.fulfill({ json: { ...config, https_port: 8443, http3_port: 8444 } }));
  const version = { current: '0.2.0', latest: 'v0.1.9', checked: true, enabled: true, update_available: false };
  await page.route('**/admin/update', route => route.fulfill({ json: version }));
  await gotoRail(page, 'Settings');
  const listener = page.locator('.insp-card', { has: page.getByRole('heading', { name: 'Listener' }) });
  await expect(listener).toContainText('HTTPS port8443');
  await expect(listener).toContainText('HTTP/3 port8444');
  await expect(listener).toContainText('30s for Compose and replays');
  const about = page.locator('.insp-card', { has: page.getByRole('heading', { name: 'About' }) });
  await expect(about).toContainText('Newer than the latest release, v0.1.9');
  await expect(about).not.toContainText('up to date');
  await page.locator('.insp-card', { hasText: 'Upstream proxy' }).getByRole('button', { name: 'Edit' }).click();
  const [dialog, input] = await Promise.all([page.getByRole('dialog'), page.getByRole('textbox', { name: /Upstream proxy URL/ })].map(one => one.boundingBox()));
  expect(input.width).toBeGreaterThan(dialog.width * 0.85);
});

test('The dashboard names the results of gRPC calls', async ({ page, request }) => {
  const metrics = await (await request.get('/api/metrics/protocol')).json();
  const grpc_status = [{ label: '0', count: 3 }, { label: '14', count: 1 }];
  await page.route('**/api/metrics/protocol', route => route.fulfill({ json: { ...metrics, grpc_calls: 4, grpc_status } }));
  await page.goto('/#dashboard');
  await expect(page.locator('.dist', { hasText: 'gRPC status' }).locator('.dist-key')).toHaveText(['OK (0)', 'UNAVAILABLE (14)']);
});

test('The setup page looks like the app', async ({ page }) => {
  await page.goto('/');
  const look = () => page.evaluate(() => getComputedStyle(document.body).backgroundColor);
  const app = await look();
  await page.goto('/setup');
  expect(await look()).toBe(app);
  expect(await page.locator('header img').evaluate(img => img.naturalWidth)).toBeGreaterThan(0);
  await expect(page.locator('header')).not.toContainText('Mobile Device Setup');
});
