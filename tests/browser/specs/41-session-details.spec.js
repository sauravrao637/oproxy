// @ts-check
const http = require('node:http');
const zlib = require('node:zlib');
const { test, expect } = require('@playwright/test');
const { importSession, resetWorkspace, sampleSession, withServer } = require('./helpers');

/** Asks for `target` with oproxy as the proxy. */
const viaProxy = (baseURL, target, method = 'GET') => new Promise((resolve, reject) => {
  const { hostname, port } = new URL(baseURL);
  const request = http.request({ hostname, port, path: target, method, headers: { host: new URL(target).host } }, reply => {
    reply.resume().on('end', resolve);
  });
  request.on('error', reject).end();
});

test.describe('Session details', () => {
  test.beforeEach(async ({ request }) => {
    await request.delete('/admin/sessions');
    await resetWorkspace(request);
  });

  const row = (page, path) => page.locator('tbody tr', { hasText: path });
  const panel = page => page.locator('.detail-panel');
  const show = async (page, session) => {
    await importSession(page.request, session);
    await page.goto('/');
    await page.locator('tbody tr').first().click();
    await expect(panel(page)).toBeVisible();
  };
  const tab = (page, name) => panel(page).locator('.tab', { hasText: name }).first().click();

  test('compressed and bodiless replies show the sizes they had', async ({ page, baseURL }) => {
    const text = 'hello '.repeat(1000);
    const answer = (req, res) => {
      const body = req.url === '/packed' ? zlib.gzipSync(text) : Buffer.from(text);
      if (req.url === '/packed') res.setHeader('content-encoding', 'gzip');
      res.writeHead(200, { 'content-type': 'text/plain', 'content-length': body.length });
      res.end(body);
    };
    await withServer(answer, async port => {
      await viaProxy(baseURL, `http://127.0.0.1:${port}/packed`);
      await viaProxy(baseURL, `http://127.0.0.1:${port}/head`, 'HEAD');
      await page.goto('/');
      await row(page, '/head').click();
      await expect(panel(page).locator('.metric', { hasText: 'Response' })).not.toContainText('KB');
      await row(page, '/packed').click();
      await expect(panel(page)).toContainText(/gzip, \d+ B for 5\.9 KB/);
      await expect(panel(page)).toContainText('Client Address');
    });
  });

  test('a body that only claims to be JSON does not stop the page', async ({ page }) => {
    for (const [id, text] of [['quote', `"${'a'.repeat(200)}`], ['escapes', `"${'\\"'.repeat(50000)}`]]) {
      await show(page, sampleSession({ id, responseHeaders: { 'content-type': 'json' }, responseBody: text }));
      await tab(page, 'Response');
      await expect(panel(page).locator('.code-body .src')).toHaveText(text, { timeout: 3000 });
    }
  });

  test('details that did not load are asked for again', async ({ page, request }) => {
    const pending = { ...sampleSession({ id: 'late', uri: 'http://a.test/late' }), response: null, metrics: null };
    await show(page, pending);
    let refused = 0;
    await page.route('**/api/sessions/late', route => (refused++ ? route.continue() : route.fulfill({ status: 503 })));
    await importSession(request, sampleSession({ id: 'late', uri: 'http://a.test/late', responseBody: '{"arrived":true}' }), true);
    await expect.poll(() => refused).toBeGreaterThan(0);
    await tab(page, 'Response');
    await expect(panel(page)).toContainText('arrived');
  });

  test('a failed gRPC call looks failed', async ({ page }) => {
    await show(page, sampleSession({
      uri: 'http://grpc.test/shop.Orders/Get',
      inspector_data: { grpc: { service: 'shop.Orders', method: 'Get', messages: [], grpc_status: '5', grpc_status_message: 'no such order' } },
    }));
    await expect(page.locator('tbody .cell-status')).toHaveAttribute('data-c', '5');
    await expect(panel(page)).toContainText('no such order');
  });

  test('what follows a reply is shown', async ({ page }) => {
    const session = sampleSession({ uri: 'http://a.test/' });
    session.response.trailers = { 'x-checksum': 'abc', 'x-api-key': 'hush' };
    await show(page, session);
    await tab(page, 'Headers');
    const trailers = panel(page).locator('.section', { hasText: 'Response Trailers' });
    await expect(trailers).toContainText('x-checksum');
    await expect(trailers).not.toContainText('hush');
  });

  test('GraphQL shows the query as text, for every operation of a batch', async ({ page }) => {
    const batch = [{ query: 'query A {\n  a\n}', variables: { id: 7 } }, { query: 'mutation B { b }' }];
    await show(page, sampleSession({
      method: 'POST',
      requestBody: JSON.stringify(batch),
      inspector_data: { graphql: { operation_type: 'query, mutation', operation_name: 'A, B', variables: null } },
    }));
    await tab(page, 'Inspector');
    await expect(panel(page)).toContainText('batch of 2');
    await expect(panel(page)).toContainText('mutation B { b }');
    await expect(panel(page)).not.toContainText('\\n');
  });

  test('a WebSocket shows the size and time of its frames', async ({ page }) => {
    const start = Date.now() - 60_000;
    const at = ms => new Date(start + ms).toISOString();
    const frame = (direction, text, ms) => ({ direction, opcode: 1, payload_len: text.length, payload_text: text, payload_hex: null, timestamp: at(ms) });
    await show(page, sampleSession({
      method: 'WS',
      timestamp: at(0),
      uri: 'ws://chat.test/room',
      status: 101,
      protocol_context: { downstream: 'web_socket', application: 'http', body_mode: 'frames', scheme: 'ws' },
      ws_frames: [frame('ClientToServer', 'hi', 100), frame('ServerToClient', 'hello', 1500)],
    }));
    await expect(page.locator('tbody tr').first()).toContainText('5 B1.50 s');
    await tab(page, 'Frames');
    await expect(panel(page)).toContainText('+1.50 s');
  });

  test('timings add up to the total, and raw is chosen for each session anew', async ({ page }) => {
    const session = (id, path) => sampleSession({
      id, uri: `http://time.test${path}`, requestHeaders: { authorization: 'Bearer top-secret' },
    });
    await importSession(page.request, session('t1', '/one'));
    await importSession(page.request, session('t2', '/two'), true);
    await page.goto('/');
    await row(page, '/one').click();
    await tab(page, 'Timing');
    const parts = await panel(page).locator('.val').allInnerTexts();
    const [total, ...phases] = parts.map(text => parseInt(text, 10)).sort((a, b) => b - a);
    expect(total).toBe(42);
    expect(phases.reduce((sum, ms) => sum + ms, 0)).toBe(total);
    await tab(page, 'Headers');
    await page.getByRole('button', { name: 'Raw', exact: true }).click();
    await page.getByRole('button', { name: 'Show raw' }).click();
    await expect(panel(page)).toContainText('top-secret');
    await row(page, '/two').click();
    await tab(page, 'Headers');
    await expect(panel(page)).not.toContainText('top-secret');
  });

  test('JSON keeps its numbers, its order and repeated keys', async ({ page }) => {
    const body = '{"id":12345678901234567890,"price":1.0,"b":1,"a":2,"a":3,"10":[],"2":{},"note":"é\\u00e9"}';
    await show(page, sampleSession({ responseBody: body }));
    await tab(page, 'Response');
    await expect(panel(page).locator('.src')).toHaveText([
      '{', '  "id": 12345678901234567890,', '  "price": 1.0,', '  "b": 1,', '  "a": 2,', '  "a": 3,',
      '  "10": [],', '  "2": {},', '  "note": "é\\u00e9"', '}',
    ].join('\n'), { useInnerText: true });
  });

  test('a live stream shows what has arrived', async ({ page, baseURL }) => {
    /** @type {import('node:http').ServerResponse} */
    let stream;
    const answer = (_, res) => {
      stream = res;
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      res.write('data: first\n\n');
    };
    await withServer(answer, async port => {
      const ended = viaProxy(baseURL, `http://127.0.0.1:${port}/live`);
      await page.goto('/');
      await expect(row(page, '/live')).toContainText('200');
      await row(page, '/live').click();
      await expect(panel(page)).toContainText('The reply is still arriving');
      await tab(page, 'Response');
      await expect(panel(page)).toContainText('data: first');
      stream.write('data: second\n\n');
      await expect(panel(page)).toContainText('data: second');
      stream.end();
      await ended;
      await expect(panel(page)).not.toContainText('still arriving');
    });
  });

  test('replaying says what is missing, and why it failed', async ({ page }) => {
    const session = sampleSession({ method: 'POST', uri: 'http://127.0.0.1:9/upload', requestBody: 'part' });
    session.request.full_size = 100;
    session.tags = ['request-cut'];
    await show(page, session);
    const sent = [];
    await page.route('**/admin/forward', route => {
      sent.push(route.request().postDataJSON());
      return route.fulfill({ status: 403, json: { error: '127.0.0.1 is on a private network' } });
    });
    const replay = () => panel(page).getByRole('button', { name: 'Replay' }).click();
    const question = page.getByRole('alertdialog');
    await replay();
    await expect(question).toContainText('does not have all of this request');
    await question.getByRole('button', { name: 'Cancel' }).click();
    expect(sent).toEqual([]);
    await replay();
    await question.getByRole('button', { name: 'Replay' }).click();
    await expect(page.getByText('Replay failed: 127.0.0.1 is on a private network')).toBeVisible();
    expect(sent).toHaveLength(1);

    await panel(page).getByRole('button', { name: 'Send to builder' }).click();
    const warning = page.getByText('oproxy kept only part of what was sent');
    await expect(warning).toBeVisible();
    await page.locator('.cmp-body-tabs .tab', { hasText: 'Body' }).click();
    await page.getByLabel('Request body', { exact: true }).fill('all of it');
    await expect(warning).toHaveCount(0);

    await page.getByRole('button', { name: 'Sessions', exact: true }).click();
    await panel(page).getByRole('button', { name: 'Send to builder' }).click();
    await expect(warning).toBeVisible();
    await page.locator('.cmp-body-tabs .tab', { hasText: 'Body' }).click();
    const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.getByRole('button', { name: 'From file' }).click()]);
    await chooser.setFiles({ name: 'all.txt', mimeType: 'text/plain', buffer: Buffer.from('all of it') });
    await expect(warning).toHaveCount(0);
  });

  test('a request that did not load is neither sent nor copied', async ({ page }) => {
    await show(page, sampleSession({ method: 'POST', uri: 'http://127.0.0.1:9/upload', requestBody: 'all of it' }));
    await page.route('**/api/sessions/*', route => route.fulfill({ status: 503, json: { error: 'try again' } }));
    let sent = 0;
    await page.route('**/admin/forward', route => { sent += 1; return route.fulfill({ json: {} }); });
    const failure = page.getByText('The request could not be loaded: try again');
    for (const name of ['Replay', 'cURL', 'Send to builder']) {
      await panel(page).getByRole('button', { name, exact: true }).click();
      await expect(failure).toBeVisible();
      await expect(failure).toBeHidden({ timeout: 8000 });
    }
    expect(sent).toBe(0);
    await expect(panel(page)).toBeVisible();
  });

  test('replayed WebSockets send binary messages, and leave pings out', async ({ page }) => {
    const frame = (opcode, size, text, hex) => ({
      direction: 'ClientToServer', opcode, payload_len: size, payload_text: text, payload_hex: hex, timestamp: new Date().toISOString(),
    });
    await show(page, sampleSession({
      method: 'WS',
      uri: 'ws://chat.test/room',
      status: 101,
      protocol_context: { downstream: 'web_socket', application: 'http', body_mode: 'frames', scheme: 'ws' },
      ws_frames: [frame(1, 2, 'hi', null), frame(9, 4, null, null), frame(2, 3, null, '00ff10'), frame(8, 0, null, null)],
    }));
    const sent = page.waitForRequest('**/admin/forward/websocket');
    await page.route('**/admin/forward/websocket', route => route.fulfill({ json: {} }));
    await panel(page).getByRole('button', { name: 'Replay' }).click();
    expect((await sent).postDataJSON().frames).toEqual([
      { opcode: 'text', payload: 'hi' }, { opcode: 'binary', payload: 'AP8Q' },
    ]);
  });

  test('a JSON body has colours, a good file name, and can be searched by the browser', async ({ page }) => {
    await show(page, sampleSession({ responseHeaders: { 'content-type': 'application/problem+json' }, responseBody: '{"token":"x","ok":true}' }));
    await page.locator('.detail-tabs button', { hasText: 'Response' }).click();
    await expect(page.locator('.code .key', { hasText: '"ok"' })).toBeVisible();
    const [download] = await Promise.all([page.waitForEvent('download'), page.getByRole('button', { name: /^Download Response Body/ }).click()]);
    expect(download.suggestedFilename()).toBe('response-body-redacted.json');

    // Nothing takes Ctrl+F from the browser while the focus is in the details.
    await page.evaluate(() => window.addEventListener('keydown', e => { window.taken = e.defaultPrevented; }));
    await page.locator('.code-body').click();
    await page.keyboard.press('Control+f');
    expect(await page.evaluate(() => window.taken)).toBe(false);
    await page.locator('.list-panel tbody tr').click();
    await page.keyboard.press('Control+f');
    await expect(page.getByLabel('Filter requests')).toBeFocused();
  });

  test('the colours of JSON can be read in both themes', async ({ page }) => {
    await show(page, sampleSession({ responseBody: '{"text":"a","number":1,"flag":true}' }));
    await tab(page, 'Response');
    await expect(panel(page).locator('.code .bool')).toBeVisible();
    for (const theme of ['dark', 'light']) {
      const contrast = await page.evaluate(theme => {
        document.documentElement.dataset.theme = theme;
        const canvas = Object.assign(document.createElement('canvas'), { width: 1, height: 1 }).getContext('2d');
        const light = color => {
          canvas.fillStyle = color;
          canvas.fillRect(0, 0, 1, 1);
          const [r, g, b] = [...canvas.getImageData(0, 0, 1, 1).data].map(v => (v / 255 <= 0.04045 ? v / 255 / 12.92 : ((v / 255 + 0.055) / 1.055) ** 2.4));
          return 0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05;
        };
        const behind = light(getComputedStyle(document.querySelector('.code')).backgroundColor);
        return Object.fromEntries(['key', 'str', 'num', 'bool'].map(kind => {
          const text = light(getComputedStyle(document.querySelector(`.code .${kind}`)).color);
          return [kind, Math.max(text, behind) / Math.min(text, behind)];
        }));
      }, theme);
      for (const [kind, ratio] of Object.entries(contrast)) expect(ratio, `${kind} in ${theme}`).toBeGreaterThan(4.5);
    }
  });

  test('a body of megabytes opens without freezing the page, and the browser finds text in it', async ({ page }) => {
    const users = Array.from({ length: 45_000 }, (_, id) => ({ id, name: `user ${id}`, ok: true, note: 'x'.repeat(50) }));
    await show(page, sampleSession({ responseHeaders: { 'content-type': 'application/json' }, responseBody: JSON.stringify(users) }));
    await page.locator('.detail-tabs button', { hasText: 'Response' }).click();
    await expect(page.locator('.code-body')).toContainText('"user 0"');
    // Laying out or colouring all lines takes many seconds.
    const last = page.locator('.code-body .src').last();
    await expect(last).toContainText(']');
    expect(await last.evaluate(el => el.checkVisibility({ contentVisibilityAuto: true }))).toBe(false);
    expect(await page.locator('.code-body *').count()).toBeLessThan(2000);
    expect(await page.evaluate(() => window.find('"user 44000"'))).toBe(true);
  });

  test('details tell the time in one zone, and that compression was undone', async ({ page }) => {
    const metrics = { latency_ms: 1, request_size_bytes: 1, response_size_bytes: 31, status_code: 200, ttfb_ms: 1, body_ms: 0, content_encoding: 'gzip', encoded_size_bytes: 51 };
    await show(page, sampleSession({ timestamp: '2026-03-04T05:06:07.089Z', metrics }));
    const shown = await page.evaluate(() => new Date('2026-03-04T05:06:07.089Z').toTimeString().slice(0, 8));
    await expect(page.locator('.detail-sub')).toContainText(`${shown}.089`);
    await expect(page.locator('.kv .v', { hasText: '.089' })).toContainText(shown);
    await page.locator('.detail-tabs button', { hasText: 'Headers' }).click();
    await expect(page.locator('.detail-panel')).toContainText('content-encoding: gzip');
  });

  test('bodies that made room for others are said to be gone', async ({ page }) => {
    const session = sampleSession({ responseBody: ' ' });
    session.response.body = '';
    session.tags = ['bodies-dropped'];
    await show(page, session);
    await expect(row(page, '/path')).toContainText('No body');
    await tab(page, 'Response');
    await expect(panel(page)).toContainText('made room for newer ones');
  });
});
