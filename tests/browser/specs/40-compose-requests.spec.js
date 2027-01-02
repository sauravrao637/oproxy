// @ts-check
const { test, expect } = require('@playwright/test');
const { gotoRail, withServer } = require('./helpers');

/** Tells what it received. */
function echo(req, res) {
  const chunks = [];
  req.on('data', chunk => chunks.push(chunk));
  req.on('end', () => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({
      method: req.method, url: req.url, headers: req.headers, body: Buffer.concat(chunks).toString(),
    }));
  });
}

test.describe('Compose requests', () => {
  test.use({ permissions: ['clipboard-read', 'clipboard-write'] });
  test.beforeEach(async ({ page }) => { await gotoRail(page, 'Compose'); });

  const url = page => page.getByLabel('Request URL');
  const reply = page => page.locator('.cmp-response');
  const pane = (page, name) => page.locator('.cmp-body-tabs .tab', { hasText: name }).first().click();
  const open = async (page, address, method = 'GET') => {
    await page.getByLabel('New request tab').click();
    await page.getByLabel('Request method').selectOption(method);
    await url(page).fill(address);
  };
  const addRow = async (page, kind, key, value) => {
    await page.getByRole('button', { name: `+ ${kind}` }).click();
    const inputs = page.locator('.kvedit-row').last().locator('input');
    await inputs.nth(0).fill(key);
    await inputs.nth(1).fill(value);
  };
  /** Sends the open request and returns what the echo server saw. */
  const send = async (page) => {
    await page.getByRole('button', { name: 'Send', exact: true }).click();
    return JSON.parse(await reply(page).locator('.code .src').textContent());
  };
  const paste = async (page, text) => {
    await url(page).focus();
    await page.evaluate(value => navigator.clipboard.writeText(value), text);
    await page.keyboard.press('Control+v');
  };
  const addVariable = async (page, name, value) => {
    await page.getByTitle('New variable').click();
    await page.getByLabel('Variable name').last().fill(name);
    await page.getByLabel('Variable value').last().fill(value);
  };

  test('open tabs survive leaving the page, and a reply still arrives', async ({ page }) => {
    await withServer((req, res) => setTimeout(() => echo(req, res), 700), async port => {
      await open(page, `http://127.0.0.1:${port}/slow`);
      await page.getByRole('button', { name: 'Send', exact: true }).click();
      await expect(page.getByRole('button', { name: 'Cancel' })).toBeVisible();
      await page.getByRole('button', { name: 'Rules', exact: true }).click();
      await page.waitForTimeout(900);
      await page.getByRole('button', { name: 'Compose', exact: true }).click();
      await expect(url(page)).toHaveValue(`http://127.0.0.1:${port}/slow`);
      await expect(reply(page)).toContainText('/slow');
      expect((await reply(page).boundingBox()).height).toBeGreaterThan(250);
    });
  });

  test('waiting can be cancelled', async ({ page }) => {
    await withServer(() => {}, async port => {
      await open(page, `http://127.0.0.1:${port}/never`);
      await url(page).press('Enter');
      await page.getByRole('button', { name: 'Cancel' }).click();
      await expect(page.getByRole('button', { name: 'Send', exact: true })).toBeEnabled();
      await expect(reply(page)).toHaveCount(0);
    });
  });

  test('closing a changed tab asks first', async ({ page }) => {
    await open(page, 'http://a.test/');
    await page.locator('.cmp-tab-x').click();
    await page.getByRole('button', { name: 'Cancel', exact: true }).click();
    await expect(url(page)).toHaveValue('http://a.test/');
    await page.locator('.cmp-tab-x').click();
    await page.getByRole('button', { name: 'Close', exact: true }).click();
    await expect(page.locator('.cmp-tab')).toHaveCount(0);
  });

  test('a pasted cURL command keeps credentials, cookies and all data', async ({ page }) => {
    await withServer(echo, async port => {
      await page.getByLabel('New request tab').click();
      await paste(page, `curl http://127.0.0.1:${port}/in -u me:pw -b 'c=1' -d a=1 -d 'b=it'\\''s'`);
      await expect(page.getByLabel('Request method')).toHaveValue('POST');
      const { method, body, headers } = await send(page);
      expect([method, body]).toEqual(['POST', "a=1&b=it's"]);
      expect(headers).toMatchObject({
        authorization: 'Basic bWU6cHc=', cookie: 'c=1', 'content-type': 'application/x-www-form-urlencoded',
      });
      await page.getByLabel('New request tab').click();
      await paste(page, 'curl http://a.test -d @body.json');
      await expect(page.locator('.ui-toast')).toContainText('body.json');
    });
  });

  test('sends what the editor shows', async ({ page }) => {
    await withServer(echo, async port => {
      await open(page, `http://127.0.0.1:${port}/echo?a=1#top`, 'POST');
      await page.getByLabel('Request body', { exact: true }).fill('left over');
      await page.getByLabel('Request method').selectOption('GET');
      await pane(page, 'Params');
      await addRow(page, 'Param', 'a', '2');
      await addRow(page, 'Param', 'a', 'x&y');
      await pane(page, 'Auth');
      await page.getByLabel('Authentication type').selectOption('basic');
      await page.getByLabel('Basic auth username').fill('j€');
      const { method, url: path, body, headers } = await send(page);
      expect([method, path, body]).toEqual(['GET', '/echo?a=1&a=2&a=x%26y', '']);
      expect(headers.authorization).toBe(`Basic ${Buffer.from('j€:').toString('base64')}`);

      await pane(page, 'Headers');
      await addRow(page, 'Header', 'bad name', 'v');
      await page.getByRole('button', { name: 'Send', exact: true }).click();
      await expect(reply(page).getByRole('alert')).toContainText('“bad name” is not a valid header name');
    });
  });

  test('variables may have dashes or be empty, and unknown ones are pointed out', async ({ page }) => {
    await withServer(echo, async port => {
      await addVariable(page, 'base-url', `127.0.0.1:${port}`);
      await addVariable(page, 'nothing', '');
      await open(page, 'http://{{base-url}}/echo?e={{nothing}}&t={{ nothing }}');
      expect((await send(page)).url).toBe('/echo?e=&t=');
      await addRow(page, 'Header', 'x-token', '{{token}}');
      await expect(page.locator('.cmp-error')).toContainText('There is no variable for {{token}}');
      await url(page).fill('http://{{host}}/');
      await expect(page.locator('.cmp-error').first()).toContainText('{{host}}');
      await expect(page.getByRole('button', { name: 'Send', exact: true })).toBeDisabled();
    });
  });

  test('replies show images, other charsets and empty bodies', async ({ page }) => {
    const pixel = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==', 'base64');
    const replies = {
      '/png': ['image/png', pixel],
      '/latin1': ['text/plain; charset=iso-8859-1', Buffer.from('grün', 'latin1')],
      '/empty': ['text/plain', ''],
    };
    await withServer((req, res) => {
      const [type, body] = replies[req.url];
      res.writeHead(200, { 'content-type': type });
      res.end(body);
    }, async port => {
      await open(page, `http://127.0.0.1:${port}/png`);
      await url(page).press('Enter');
      await expect.poll(() => reply(page).locator('img').evaluate(img => img.naturalWidth)).toBe(1);
      await expect(reply(page)).toContainText(`${pixel.length} B`);
      await url(page).fill(`http://127.0.0.1:${port}/latin1`);
      await url(page).press('Enter');
      await expect(reply(page).locator('.code .src')).toHaveText('grün');
      await url(page).fill(`http://127.0.0.1:${port}/empty`);
      await url(page).press('Enter');
      await expect(reply(page)).toContainText('The reply has no body.');
    });
  });

  test('says why a WebSocket did not open', async ({ page }) => {
    await withServer((req, res) => { res.writeHead(200); res.end('no'); }, async port => {
      await page.getByLabel('New request tab').click();
      await page.getByRole('button', { name: 'WS', exact: true }).click();
      await url(page).fill(`ws://127.0.0.1:${port}/`);
      await url(page).press('Enter');
      await expect(reply(page).getByRole('alert')).toContainText('did not open a WebSocket');
    });
  });

  test('copied commands match what is sent', async ({ page }) => {
    const copied = async () => {
      await page.locator('.cmp-req-line').getByRole('button', { name: 'cURL' }).click();
      return page.evaluate(() => navigator.clipboard.readText());
    };
    await open(page, 'http://a.test/', 'POST');
    await page.getByLabel('Request body', { exact: true }).fill('{"x":1}');
    expect(await copied()).toBe(`curl -X 'POST' -H 'content-type: application/json' --data-raw '{"x":1}' 'http://a.test/'`);
    await page.getByRole('button', { name: 'none', exact: true }).click();
    expect(await copied()).toBe(`curl -X 'POST' 'http://a.test/'`);
    await page.getByLabel('Request method').selectOption('HEAD');
    expect(await copied()).toBe(`curl --head 'http://a.test/'`);
    await page.getByRole('button', { name: 'raw', exact: true }).click();
    await page.getByLabel('Request body', { exact: true }).fill('x');
    expect(await copied()).toContain(`curl -X HEAD --ignore-content-length -H 'Connection: close'`);
  });

  test('exported collections can be imported again', async ({ page }) => {
    await addVariable(page, 'host', 'a.test');
    await open(page, 'http://{{host}}/saved');
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    await page.getByLabel('Save request name').press('Enter');
    const download = page.waitForEvent('download');
    await page.getByRole('button', { name: 'Export', exact: true }).click();
    const file = await (await download).path();
    await page.evaluate(() => localStorage.clear());
    await page.reload();
    await page.getByRole('button', { name: 'Compose', exact: true }).click();
    await expect(page.locator('.cmp-coll')).toHaveCount(0);

    await page.getByLabel('Collections file').setInputFiles(file);
    await page.locator('.cmp-req').click();
    await expect(url(page)).toHaveValue('http://{{host}}/saved');
    await expect(page.locator('.cmp-resolved')).toContainText('http://a.test/saved');
    await page.getByLabel('Collections file').setInputFiles({ name: 'other.json', mimeType: 'application/json', buffer: Buffer.from('{}') });
    await expect(page.locator('.ui-toast')).toContainText('other.json cannot be imported');
  });

  test('files with broken frames and rows can be opened', async ({ page }) => {
    const requests = [{ name: 'odd', kind: 'websocket', url: 'ws://a.test/', wsFrames: [null, { payload: 7 }], headers: [null] }, null];
    const buffer = Buffer.from(JSON.stringify({ collections: [{ name: 'Bad', requests }, null], variables: [null] }));
    await page.getByLabel('Collections file').setInputFiles({ name: 'bad.json', mimeType: 'application/json', buffer });
    await page.locator('.cmp-req', { hasText: 'odd' }).click();
    await expect(url(page)).toHaveValue('ws://a.test/');
  });

  const save = async (page, name) => {
    await page.getByRole('button', { name: 'Save', exact: true }).click();
    await page.getByLabel('Save request name').fill(name);
    await page.getByLabel('Save request name').press('Enter');
  };

  test('two browser tabs share collections and variables', async ({ page, context }) => {
    const other = await context.newPage();
    await gotoRail(other, 'Compose');
    await open(page, 'http://a.test/one');
    await save(page, 'one');
    await expect(other.locator('.cmp-req')).toHaveText([/one/]);
    await open(other, 'http://a.test/two');
    await save(other, 'two');
    await addVariable(page, 'host', 'a.test');
    for (const tab of [page, other]) {
      await expect(tab.locator('.cmp-req')).toHaveText([/one/, /two/]);
      await expect(tab.getByLabel('Variable name')).toHaveValue('host');
    }
  });

  test('says so when the browser cannot store collections', async ({ page }) => {
    await page.evaluate(() => { Storage.prototype.setItem = () => { throw new Error('quota exceeded'); }; });
    await open(page, 'http://a.test/kept');
    await save(page, 'kept');
    await expect(page.locator('.ui-toast')).toContainText('quota exceeded');
    await open(page, 'http://a.test/second');
    await save(page, 'second');
    await expect(page.locator('.cmp-req')).toHaveText([/kept/, /second/]);

    const other = await page.context().newPage();
    await gotoRail(other, 'Compose');
    await open(other, 'http://a.test/other');
    await save(other, 'other');
    await expect(other.locator('.cmp-req')).toHaveText([/other/]);
    await expect(page.locator('.cmp-req')).toHaveText([/kept/, /second/]);
  });

  test('says that saving leaves out credentials', async ({ page }) => {
    await open(page, 'http://a.test/');
    await pane(page, 'Auth');
    const note = page.getByText('Saving the request leaves these out');
    await expect(note).toHaveCount(0);
    await page.getByLabel('Authentication type').selectOption('bearer');
    await expect(note).toBeVisible();
  });

  test('Beautify changes nothing but the spacing', async ({ page }) => {
    await open(page, 'http://a.test/', 'POST');
    const body = page.getByLabel('Request body', { exact: true });
    await body.fill('{"id":12345678901234567890,"price":1.0,"a":1,"a":2}');
    await page.getByRole('button', { name: 'Beautify' }).click();
    await expect(body).toHaveValue('{\n  "id": 12345678901234567890,\n  "price": 1.0,\n  "a": 1,\n  "a": 2\n}');
  });

  test('headers that are added while a file is read stay', async ({ page }) => {
    await open(page, 'http://a.test/', 'POST');
    await page.evaluate(() => {
      const read = FileReader.prototype.readAsDataURL;
      FileReader.prototype.readAsDataURL = function (file) { window.finishReading = () => read.call(this, file); };
    });
    const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.getByRole('button', { name: 'From file' }).click()]);
    await chooser.setFiles({ name: 'a.png', mimeType: 'image/png', buffer: Buffer.from([0, 255]) });
    await pane(page, 'Headers');
    await addRow(page, 'Header', 'x-added', 'meanwhile');
    await page.evaluate(() => window.finishReading());
    await expect(page.getByLabel('Header', { exact: true }).last()).toHaveValue('content-type');
    const names = await page.getByLabel('Header', { exact: true }).evaluateAll(rows => rows.map(row => row.value));
    expect(names).toContain('x-added');
  });

  test('a body can come from a file, byte for byte', async ({ page }) => {
    const bytes = Buffer.from([0, 255, 10, 13, 128]);
    const received = [];
    const collect = (req, res) => {
      const chunks = [];
      req.on('data', chunk => chunks.push(chunk));
      req.on('end', () => { received.push({ type: req.headers['content-type'], body: Buffer.concat(chunks) }); res.end('ok'); });
    };
    await withServer(collect, async port => {
      await open(page, `http://127.0.0.1:${port}/file`, 'POST');
      const choose = async () => {
        const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.getByRole('button', { name: 'From file' }).click()]);
        await chooser.setFiles({ name: 'a.png', mimeType: 'image/png', buffer: bytes });
        await expect(page.getByText('Binary body, 5 B')).toBeVisible();
        await page.getByRole('button', { name: 'Send', exact: true }).click();
      };
      // A row that is off says nothing about the type.
      await pane(page, 'Headers');
      await addRow(page, 'Header', 'content-type', 'text/plain');
      await page.locator('.kvedit-row').last().getByRole('button', { name: 'Toggle header row' }).click();
      await pane(page, 'Body');
      await choose();
      await expect.poll(() => received.length).toBe(1);
      expect(received[0]).toEqual({ type: 'image/png', body: bytes });

      await open(page, `http://127.0.0.1:${port}/shop.Orders/Get`);
      await page.getByRole('button', { name: 'gRPC', exact: true }).click();
      await choose();
      await expect.poll(() => received.length).toBe(2);
      // gRPC puts five bytes before a message: whether it is compressed, and its length.
      expect(received[1]).toEqual({ type: 'application/grpc+proto', body: Buffer.concat([Buffer.from([0, 0, 0, 0, 5]), bytes]) });
    });
  });

  test('the command for a WebSocket sends its messages', async ({ page }) => {
    await page.getByLabel('New request tab').click();
    await page.getByRole('button', { name: 'WS', exact: true }).click();
    await url(page).fill('ws://a.test/chat');
    const copied = async () => {
      await page.getByRole('button', { name: /websocat/ }).click();
      return page.evaluate(() => navigator.clipboard.readText());
    };
    expect(await copied()).toBe("printf '%s\\n' 'hello' | websocat --no-close 'ws://a.test/chat'");
    await page.getByLabel('WebSocket opcode').selectOption('ping');
    expect(await copied()).toBe("websocat 'ws://a.test/chat'");
  });

  test('Ctrl+Enter sends from any field', async ({ page }) => {
    await withServer(echo, async port => {
      await open(page, `http://127.0.0.1:${port}/keys`, 'POST');
      await page.getByLabel('Request body', { exact: true }).fill('typed');
      await page.keyboard.press('Control+Enter');
      await expect(reply(page)).toContainText('typed');
    });
  });

  test('leaving the page asks about unsaved requests', async ({ page }) => {
    const questions = [];
    page.on('dialog', dialog => { questions.push(dialog.type()); return dialog.accept(); });
    await page.reload();
    expect(questions).toEqual([]);
    await page.getByRole('button', { name: 'Compose', exact: true }).click();
    await open(page, 'http://a.test/unsaved');
    await page.reload();
    expect(questions).toEqual(['beforeunload']);
  });

  test('a JSON reply is laid out, and the parameters of the URL are counted', async ({ page }) => {
    await withServer((_, res) => { res.setHeader('content-type', 'application/json'); res.end('{"id":12345678901234567890,"ok":true}'); }, async port => {
      await open(page, `http://127.0.0.1:${port}/?a=1&b=2`);
      await expect(page.locator('.cmp-body-tabs .tab', { hasText: 'Params' })).toHaveText('Params2');
      await pane(page, 'Params');
      await expect(page.getByText('The URL has 2 parameters of its own.')).toBeVisible();
      await page.getByRole('button', { name: 'Send', exact: true }).click();
      await expect(reply(page).locator('.src')).toHaveText(/^\{\n {2}"id": 12345678901234567890,\n {2}"ok": true\n\}$/);
      await reply(page).getByRole('button', { name: 'headers' }).click();
      expect(await reply(page).locator('.kv').evaluate(el => parseFloat(getComputedStyle(el).paddingLeft))).toBeGreaterThan(8);
    });
  });

  test('an empty WebSocket message is said to be empty', async ({ page }) => {
    await page.route('**/admin/forward/websocket', route => route.fulfill({ json: {
      status: 101, headers: {}, frames: [{ direction: 'server', opcode: 'text', payload: '', payload_len: 0 }, { direction: 'server', opcode: 'text', payload: '0', payload_len: 1 }],
    } }));
    await page.getByLabel('New request tab').click();
    await page.getByRole('button', { name: 'WS', exact: true }).click();
    await url(page).fill('ws://127.0.0.1:1/');
    await page.getByRole('button', { name: 'Send', exact: true }).click();
    await expect(reply(page).locator('.kv .v')).toHaveText(['empty', '0']);
  });
});
