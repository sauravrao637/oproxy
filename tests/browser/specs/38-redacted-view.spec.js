// @ts-check
const http = require('http');
const { test, expect } = require('@playwright/test');
const { gotoRail, importSession, resetWorkspace, sampleSession } = require('./helpers');

const SECRET = 'do-not-show';

test.describe('The redacted view hides secrets everywhere', () => {
  test.beforeEach(async ({ page, request, context }) => {
    await context.grantPermissions(['clipboard-read', 'clipboard-write']);
    await resetWorkspace(request);
    const session = sampleSession({
      id: 'secretive',
      host: 'secret.example.com',
      uri: `http://secret.example.com/graphql?access_token=${SECRET}&page=2`,
      inspector_data: { graphql: { operation_type: 'mutation', operation_name: 'Login', variables: { password: SECRET, user: 'dev' } } },
      ws_frames: [
        { timestamp: '2026-01-01T00:00:00Z', direction: 'ClientToServer', opcode: 1, payload_len: 40, payload_text: `{"token":"${SECRET}","hello":"world"}` },
        { timestamp: '2026-01-01T00:00:01Z', direction: 'ServerToClient', opcode: 2, payload_len: 2, payload_hex: 'c0ffee' },
      ],
    });
    await importSession(request, {
      ...session,
      flow: [{ type: 'forwarded', target: session.request.uri }],
    });
    await page.goto('/');
    await page.locator('tbody tr').first().click();
  });

  test.afterEach(async ({ request }) => { await request.delete('/admin/sessions'); });

  const everything = (page) => page.evaluate(() => document.documentElement.outerHTML);

  async function openEveryTab(page, check) {
    for (const tab of await page.locator('.detail-tabs button.tab').all()) {
      await tab.click();
      for (const frame of await page.locator('.grpc-msg-head').all()) await frame.click();
      await check(await tab.innerText());
    }
  }

  test('in the list, on every tab and in tooltips', async ({ page }) => {
    await expect(page.locator('.cell-path')).toContainText('page=2');
    await openEveryTab(page, async (tab) => expect(await everything(page), tab).not.toContain(SECRET));

    await page.getByRole('button', { name: 'Raw', exact: true }).click();
    await page.getByRole('button', { name: 'Show raw' }).click();
    const shown = [];
    await openEveryTab(page, async (tab) => {
      if ((await page.locator('.detail-panel').innerText()).includes(SECRET)) shown.push(tab.split('\n')[0]);
    });
    expect(shown).toEqual(expect.arrayContaining(['Overview', 'Frames', 'Inspector']));
  });

  test('also at a depth that nobody writes by hand', async ({ page }) => {
    const nested = (depth, inner) => '['.repeat(depth) + inner + ']'.repeat(depth);
    const [shown, milliseconds] = await page.evaluate(body => {
      const start = performance.now();
      return [window.redactBodyText(body, 'application/json'), performance.now() - start];
    }, `{"kept":${nested(5000, '1')},"password":${nested(20000, `"${SECRET}"`)}}`);
    expect(shown).toContain('"kept"');
    expect(shown).not.toContain(SECRET);
    expect(milliseconds).toBeLessThan(1000);

    // Some browsers cannot read such JSON at all.
    expect(await page.evaluate(body => {
      const { parse } = JSON;
      JSON.parse = () => { throw new RangeError('too much recursion'); };
      try { return window.redactBodyText(body, 'application/json'); } finally { JSON.parse = parse; }
    }, `{"password":["${SECRET}"]}`)).not.toContain(SECRET);
  });

  test('in what the Assistant sends to the provider', async ({ page }) => {
    let prompt = '';
    const provider = http.createServer((req, res) => {
      req.on('data', chunk => { prompt += chunk; });
      req.on('end', () => {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ choices: [{ message: { role: 'assistant', content: 'Done.' } }] }));
      });
    });
    await new Promise(resolve => provider.listen(0, '127.0.0.1', () => resolve(undefined)));
    try {
      await page.locator('tbody tr').first().click({ button: 'right' });
      await page.getByRole('menuitem', { name: 'Ask Assistant' }).click();
      await page.getByLabel('Provider base URL').fill(`http://127.0.0.1:${/** @type {any} */ (provider.address()).port}/v1`);
      await page.getByLabel('Model').fill('fake-model');
      await page.getByLabel('Assistant message').fill('explain this');
      await page.getByRole('button', { name: 'Send', exact: true }).click();
      await expect(page.getByText('Done.')).toBeVisible();
      expect(prompt).toContain('secret.example.com');
      expect(prompt).not.toContain(SECRET);
    } finally {
      provider.close();
    }
  });

  test('in a copied command, unless it is raw', async ({ page, request }) => {
    await importSession(request, sampleSession({ id: 'plain', host: 'plain.example.com', uri: `http://plain.example.com/a?api_key=${SECRET}&page=2` }));
    await page.reload();
    await page.locator('tbody tr').first().click();
    const clipboard = () => page.evaluate(() => navigator.clipboard.readText());
    await page.getByTitle('Copy as cURL').click();
    await expect.poll(clipboard).toContain('page=2');
    expect(await clipboard()).not.toContain(SECRET);
    await page.getByTitle(/Copy raw cURL/).click();
    await page.getByRole('alertdialog').getByRole('button', { name: 'Copy' }).click();
    await expect.poll(clipboard).toContain(SECRET);
  });
});

test.describe('Dialogs treat values as text', () => {
  test('names and addresses survive editing unchanged', async ({ page }) => {
    await page.goto('/');
    await page.waitForFunction(() => 'formDialog' in window);
    const value = `a?x=1&copy=2 "quoted" <img src=x onerror="window.pwned=1"> &amp;`;
    const open = (script, args) => page.evaluate(
      ([name, params]) => { window['answer'] = undefined; window[name](...params).then(result => { window['answer'] = result; }); }, [script, args]);
    const dialog = page.locator('form.ui-dialog');

    await open('ask', [value, value]);
    await expect(dialog.getByRole('heading')).toHaveText(value);
    await page.keyboard.press('Enter');
    expect(await page.evaluate(() => window['answer'])).toBe(value);

    await open('formDialog', [value, [
      { name: 'url', label: value, value },
      { name: 'text', type: 'textarea', value: `\n${value}` },
      { name: 'pick', type: 'select', value, options: [{ value: 'other', label: 'Other' }, { value, label: value }] },
      { name: 'many', type: 'checkboxGroup', value: [value], options: [{ value, label: value }, { value: 'off', label: 'Off' }] },
    ]]);
    await dialog.getByRole('button', { name: 'Save' }).click();
    expect(await page.evaluate(() => window['answer'])).toEqual({ url: value, text: value, pick: value, many: [value] });
    expect(await page.evaluate(() => window['pwned'])).toBeUndefined();

    await open('ask', ['Name', 'x']);
    for (let i = 0; i < 4; i += 1) {
      await page.keyboard.press('Tab');
      expect(await dialog.evaluate(node => node.contains(document.activeElement))).toBe(true);
    }
    await page.keyboard.press('Escape');
    await expect(dialog).toHaveCount(0);
    expect(await page.evaluate(() => window['answer'])).toBeNull();
  });

  test('a webhook address keeps its query string', async ({ page, request }) => {
    const url = 'https://hooks.example.com/in?a=1&copy=2';
    const hooks = async () => (await (await request.get('/admin/webhooks')).json()).filter(hook => hook.name === 'Kept');
    const removeAll = async () => { for (const { id } of await hooks()) await request.delete(`/admin/webhooks/${id}`); };
    await removeAll();
    await request.post('/admin/webhooks', { data: { id: '', name: 'Kept', url, enabled: false, events: ['response_captured'] } });
    try {
      await gotoRail(page, 'Webhooks');
      await page.getByLabel(`Edit webhook ${url}`).first().click();
      const saved = page.waitForResponse(res => res.request().method() === 'PUT');
      await page.getByRole('dialog').getByRole('button', { name: 'Save' }).click();
      await saved;
      expect((await hooks()).map(hook => hook.url)).toEqual([url]);
    } finally {
      await removeAll();
    }
  });
});

test('the JWT view does not claim to have checked a signature', async ({ page, request }) => {
  const jwt = (id, alg_none_warning, expired) => sampleSession({
    id, host: 'jwt.example.com', uri: `http://jwt.example.com/${id}`,
    inspector_data: { jwt: { header: { alg: 'HS256' }, claims: { sub: 'dev' }, expired, alg_none_warning } },
  });
  await resetWorkspace(request);
  await request.post('/admin/sessions/import', { data: { sessions: [jwt('signed', false, true), jwt('unsigned', true, false)], merge: false } });
  await page.goto('/');
  const panel = page.locator('.detail-panel');
  const open = async (path) => {
    await page.locator('tbody tr', { hasText: path }).click();
    await page.locator('.detail-tabs button', { hasText: 'Inspector' }).click();
  };
  await open('/signed');
  await expect(panel).toContainText('signature not checked · expired');
  await expect(panel).not.toContainText(/verified|signature ok/);
  await open('/unsigned');
  await expect(panel).toContainText('not signed · no expiry');
  await expect(panel).toContainText('anyone could have made it');
  await request.delete('/admin/sessions');
});

test('the app fits a small laptop window', async ({ page }) => {
  await page.setViewportSize({ width: 1024, height: 768 });
  await page.goto('/');
  await expect(page.locator('.topbar')).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(1024);
  const controls = await page.locator('.topbar button').all();
  for (const control of controls) {
    const bounds = await control.boundingBox();
    expect((bounds?.x || 0) + (bounds?.width || 0)).toBeLessThanOrEqual(1024);
  }
});
