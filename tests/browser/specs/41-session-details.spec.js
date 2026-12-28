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

  test('a failed gRPC call looks failed', async ({ page }) => {
    await show(page, sampleSession({
      uri: 'http://grpc.test/shop.Orders/Get',
      inspector_data: { grpc: { service: 'shop.Orders', method: 'Get', messages: [], grpc_status: '5', grpc_status_message: 'no such order' } },
    }));
    await expect(page.locator('tbody .cell-status')).toHaveAttribute('data-c', '5');
    await expect(panel(page)).toContainText('no such order');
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
});
