// @ts-check
const http = require('http');
const net = require('net');
const { test, expect } = require('@playwright/test');

// Features that can change traffic must leave everything else in it alone.
// A new one belongs in FEATURES, and in EDITS if it can change a body.

// Not valid text: every byte value, after a PNG signature.
const BINARY = Buffer.from([0x89, 0x50, 0x4e, 0x47, ...Array(256).keys()]);
const COOKIES = ['a=1', 'b=2'];

const location = { path: '/fidelity', mode: 'glob', methods: [] };
const script = (code) => ['/admin/scripts', { id: '', name: 'fidelity', enabled: true, code }];
const rule = (...actions) => ['/admin/rule-sets', { id: '', name: 'fidelity', enabled: true, location, applies_to: 'both', actions }];
const breakpoint = (bp_type) => ['/admin/breakpoints', { id: '', location, bp_type, enabled: true }];
const mapTo = (port) => ['/admin/map-remote-rules', { id: '', name: 'fidelity', enabled: true, location, destination: `http://127.0.0.1:${port}` }];

const addHeader = (message) => { message.headers['x-edited'] = 'yes'; };
const setBody = (text) => (message) => { message.body = text; delete message.body_encoding; };

const FEATURES = {
  'no feature': {},
  'an unrelated script': { create: [script('if request and request.uri == "http://other.test/" then request.body = "x" end')] },
  'a script that adds a header': { create: [script('if request then request.headers["x-edited"] = "yes" end if response then response.headers["x-edited"] = "yes" end')] },
  'a rule that adds a header': { create: [rule({ type: 'set_header', name: 'x-edited', value: 'yes' })] },
  'a replace rule without a match': { create: [rule({ type: 'replace_body', pattern: 'absent', replacement: 'x' })] },
  'a held request, resumed': { create: [breakpoint('Request')], resolve: 'continue' },
  'a held request, edited': { create: [breakpoint('Request')], resolve: addHeader },
  'a held response, resumed': { create: [breakpoint('Response')], resolve: 'continue' },
  'a held response, edited': { create: [breakpoint('Response')], resolve: addHeader },
  // The host does not exist, so this only works while the route is kept.
  'a mapped request, held and edited': { host: 'mapped.invalid', map: true, create: [breakpoint('Request')], resolve: addHeader },
};

const EDITS = {
  'a script': (text) => ({ create: [script(`if request then request.body = "${text}" end if response then response.body = "${text}" end`)] }),
  'a rule': (text) => ({ create: [rule({ type: 'replace_body', pattern: '(?s)^.+$', replacement: text })] }),
  'a held request': (text) => ({ create: [breakpoint('Request')], resolve: setBody(text), only: 'request' }),
  'a held response': (text) => ({ create: [breakpoint('Response')], resolve: setBody(text), only: 'response' }),
};

test.describe('Messages keep what a feature did not change', () => {
  /** @type {import('http').Server} */ let upstream;
  /** @type {Buffer[]} */ let received;
  /** @type {{ mime: string, body: Buffer }} */ let reply;
  /** @type {string[]} */ let created;
  let port;

  test.beforeEach(async ({ request }) => {
    received = [];
    created = [];
    upstream = http.createServer(async (req, res) => {
      received.push(await read(req));
      res.writeHead(200, { 'content-type': reply.mime, 'content-length': reply.body.length, 'set-cookie': COOKIES });
      res.end(reply.body);
    });
    await new Promise(resolve => upstream.listen(0, '127.0.0.1', () => resolve(undefined)));
    port = /** @type {any} */ (upstream.address()).port;
    await request.delete('/admin/sessions');
  });

  test.afterEach(async ({ request }) => {
    upstream.close();
    for (const url of created) await request.delete(url);
    for (const { id } of await (await request.get('/admin/breakpoints/pending')).json()) {
      await request.post(`/admin/breakpoints/pending/${id}/resolve`, { data: { action: 'drop' } });
    }
    await request.delete('/admin/sessions');
  });

  async function read(stream) {
    const chunks = [];
    for await (const chunk of stream) chunks.push(chunk);
    return Buffer.concat(chunks);
  }

  function send(baseURL, host, mime, body) {
    return new Promise((resolve, reject) => {
      const req = http.request({
        host: '127.0.0.1', port: new URL(baseURL).port, method: 'POST', path: `http://${host}/fidelity`,
        headers: { host, 'content-type': mime, 'content-length': body.length },
      }, async res => {
        try { resolve({ status: res.statusCode, headers: res.headers, body: await read(res) }); } catch (e) { reject(e); }
      });
      req.on('error', reject);
      req.end(body);
    });
  }

  async function resolveHeld(request, resolution) {
    let held = [];
    await expect.poll(async () => {
      held = await (await request.get('/admin/breakpoints/pending')).json();
      return held.length;
    }).toBe(1);
    const [{ id, context }] = held;
    let data = { action: 'continue' };
    if (typeof resolution === 'function') {
      resolution(context.Request || context.Response);
      data = /** @type {any} */ ({ action: 'modify', context });
    }
    expect((await request.post(`/admin/breakpoints/pending/${id}/resolve`, { data })).ok()).toBe(true);
  }

  async function exchange({ request, baseURL }, feature, mime, body) {
    reply = { mime, body };
    for (const [url, data] of [...(feature.map ? [mapTo(port)] : []), ...(feature.create || [])]) {
      const res = await request.post(url, { data });
      expect(res.ok(), await res.text()).toBe(true);
      created.push(`${url}/${(await res.json()).id}`);
    }
    const [response] = await Promise.all([
      send(baseURL, feature.host || `127.0.0.1:${port}`, mime, body),
      feature.resolve && resolveHeld(request, feature.resolve),
    ]);
    return response;
  }

  for (const [name, feature] of Object.entries(FEATURES)) {
    test(`binary traffic is exact with ${name}`, async ({ request, baseURL }) => {
      const response = await exchange({ request, baseURL }, feature, 'image/png', BINARY);
      expect(response.status).toBe(200);
      expect(received).toHaveLength(1);
      expect(received[0].equals(BINARY)).toBe(true);
      expect(response.body.equals(BINARY)).toBe(true);
      expect(response.headers['set-cookie']).toEqual(COOKIES);

      // Recorded once, with its response.
      await expect.poll(async () => {
        const { sessions } = await (await request.get('/api/sessions')).json();
        return sessions.map(s => s.response?.status);
      }).toEqual([200]);
    });
  }

  for (const [name, edit] of Object.entries(EDITS)) {
    for (const [size, text] of [['longer', 'much longer than the original'], ['shorter', 'x']]) {
      test(`${name} can make a body ${size}`, async ({ request, baseURL }) => {
        const feature = edit(text);
        const response = await exchange({ request, baseURL }, feature, 'text/plain', Buffer.from('original'));
        expect(received[0].toString()).toBe(feature.only === 'response' ? 'original' : text);
        expect(response.body.toString()).toBe(feature.only === 'request' ? 'original' : text);
        expect(response.headers['set-cookie']).toEqual(COOKIES);
      });
    }
  }
});

test.describe('An upstream that breaks off', () => {
  const replies = {
    'with a known length': 'HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{"partial":',
    'in chunks': 'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nb\r\n{"partial":\r\n',
  };
  for (const [name, reply] of Object.entries(replies)) {
    test(`${name} is not passed on as a complete response`, async ({ request, baseURL }) => {
      const upstream = net.createServer(socket => {
        socket.on('error', () => {});
        socket.once('data', () => socket.write(reply, () => setTimeout(() => socket.destroy(), 50)));
      });
      await new Promise(resolve => upstream.listen(0, '127.0.0.1', () => resolve(undefined)));
      const host = `127.0.0.1:${/** @type {any} */ (upstream.address()).port}`;
      try {
        await request.delete('/admin/sessions');
        const complete = await new Promise(resolve => {
          http.get({ host: '127.0.0.1', port: new URL(baseURL || '').port, path: `http://${host}/`, headers: { host } }, res => {
            res.on('error', () => resolve(false));
            res.resume().on('close', () => resolve(res.complete && res.statusCode === 200));
          }).on('error', () => resolve(false));
        });
        expect(complete).toBe(false);

        await expect.poll(async () => {
          const { sessions } = await (await request.get('/api/sessions')).json();
          return JSON.stringify(sessions.map(s => s.flow));
        }).toContain('"failed"');
      } finally {
        upstream.close();
        await request.delete('/admin/sessions');
      }
    });
  }
});

test('headers sent several times are shown, copied and replayed in full', async ({ page, request, baseURL }) => {
  const received = [];
  const upstream = http.createServer((req, res) => {
    received.push(req.rawHeaders.filter((_, i, all) => all[i - 1]?.toLowerCase() === 'x-tag'));
    res.writeHead(200, { 'set-cookie': ['one=1; Path=/', 'two=2'], 'x-latin': 'caf\u00e9' });
    res.end('ok');
  });
  await new Promise(resolve => upstream.listen(0, '127.0.0.1', () => resolve(undefined)));
  const host = `127.0.0.1:${/** @type {any} */ (upstream.address()).port}`;
  try {
    await request.delete('/admin/sessions');
    const latin = await new Promise((resolve, reject) => {
      http.get({
        host: '127.0.0.1', port: new URL(baseURL || '').port, path: `http://${host}/repeated`,
        headers: { host, 'x-tag': ['a', 'b'], cookie: 'sid=3' },
      }, res => { res.resume().on('end', () => resolve(res.headers['x-latin'])); }).on('error', reject);
    });
    expect(latin).toBe('caf\u00e9');

    await page.goto('/');
    await page.locator('tbody tr', { hasText: '/repeated' }).click();
    await page.locator('.detail-tabs button', { hasText: 'Cookies' }).click();
    await page.getByRole('button', { name: 'Raw', exact: true }).click();
    await page.getByRole('button', { name: 'Show raw' }).click();
    await expect(page.locator('.detail-panel')).toContainText('Path=/');
    for (const name of ['sid', 'one', 'two']) {
      await expect(page.locator('.detail-panel .kv .k', { hasText: name })).toHaveCount(1);
    }
    await page.getByTitle('Replay this request').click();
    await expect.poll(() => received).toEqual([['a', 'b'], ['a', 'b']]);
  } finally {
    upstream.close();
    await request.delete('/admin/sessions');
  }
});
