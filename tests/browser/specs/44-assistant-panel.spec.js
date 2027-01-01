// @ts-check
const { test, expect } = require('@playwright/test');
const { withServer } = require('./helpers');

/** Runs `use` with a provider that answers each chat request with `answer(messages)`. */
const withProvider = (answer, use) => withServer((req, res) => {
  let body = '';
  req.on('data', chunk => { body += chunk; });
  req.on('end', () => {
    const { status = 200, ...reply } = answer(JSON.parse(body).messages);
    res.writeHead(status, { 'content-type': 'application/json' });
    res.end(JSON.stringify(status === 200 ? { choices: [{ message: { role: 'assistant', ...reply } }] } : reply));
  });
}, use);

const call = (name, args) => ({
  content: null,
  tool_calls: [{ id: 'call_1', type: 'function', function: { name, arguments: JSON.stringify(args) } }],
});

const messages = page => page.locator('.assistant-msg');
const cards = page => page.locator('.assistant-action');

async function openAssistant(page, port) {
  await page.goto('/');
  await page.getByRole('button', { name: 'Open assistant' }).click();
  await page.getByLabel('Provider base URL').fill(`http://127.0.0.1:${port}`);
  await page.getByLabel('Model', { exact: true }).fill('fake');
}

async function ask(page, text) {
  const input = page.getByLabel('Assistant message');
  await input.fill(text);
  await input.press('Enter');
}

test.describe('Assistant panel', () => {
  test('closing the panel keeps the chat and what waits for approval', async ({ page }) => {
    const answer = () => call('propose_dns_override', { operation: 'set', host: 'api.a.test', ip: 'staging.a.test' });
    await withProvider(answer, async port => {
      await openAssistant(page, port);
      await ask(page, 'use staging');
      await expect(cards(page)).toContainText('Resolve api.a.test to staging.a.test');
      await expect(cards(page).locator('dt', { hasText: 'api.a.test' }).locator('+ dd')).toHaveText('staging.a.test');

      await page.getByLabel('Close assistant').click();
      await expect(page.getByRole('dialog', { name: 'Assistant' })).toBeHidden();
      await page.getByRole('button', { name: 'Open assistant' }).click();
      await expect(messages(page).filter({ hasText: 'use staging' })).toBeVisible();
      await expect(cards(page)).toBeVisible();

      await page.getByRole('button', { name: 'New chat' }).click();
      await expect(messages(page)).toHaveCount(1);
      await expect(cards(page)).toBeVisible();
      await cards(page).getByRole('button', { name: 'Dismiss' }).click();
    });
  });

  test('Esc closes the panel from where one types', async ({ page }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Open assistant' }).click();
    const panel = page.getByRole('dialog', { name: 'Assistant' });
    const message = page.getByLabel('Assistant message');
    await message.fill('half a question');
    await message.press('Escape');
    await expect(panel).toBeHidden();
    await page.getByRole('button', { name: 'Open assistant' }).click();
    await expect(message).toHaveValue('half a question');
  });

  test('the newest message is in view, also after opening the panel again', async ({ page }) => {
    await withProvider(() => ({ content: `${'line\n\n'.repeat(60)}THE END` }), async port => {
      await openAssistant(page, port);
      await ask(page, 'tell me a lot');
      await expect(page.getByText('THE END')).toBeInViewport();
      await page.getByLabel('Close assistant').click();
      await page.getByRole('button', { name: 'Open assistant' }).click();
      await expect(page.getByText('THE END')).toBeInViewport();
    });
  });

  test('a provider error shows once, readable, and does not get in the way', async ({ page }) => {
    const seen = [];
    const answer = chat => {
      seen.push(chat.filter(message => message.role !== 'system'));
      return seen.length > 1 ? { content: 'Fine now' } : { status: 402, error: { message: 'no credits left' } };
    };
    await withProvider(answer, async port => {
      await openAssistant(page, port);
      await ask(page, 'hello');
      await expect(messages(page).last()).toContainText('The provider answered 402 Payment Required: no credits left');
      await expect(page.getByText('no credits left')).toHaveCount(1);
      await page.getByLabel('Assistant message').fill('again');
      await page.getByRole('button', { name: 'Send' }).click();
      await expect(messages(page).last()).toContainText('Fine now');
    });
    expect(seen[1].map(message => message.content)).toEqual(['hello', 'again']);
  });

  test('Enter sends and Shift+Enter starts a new line', async ({ page }) => {
    let last;
    await withProvider(chat => { last = chat.at(-1).content; return { content: 'ok' }; }, async port => {
      await openAssistant(page, port);
      const input = page.getByLabel('Assistant message');
      await input.focus();
      await input.pressSequentially('one');
      await input.press('Shift+Enter');
      await input.pressSequentially('two');
      await expect(input).toHaveValue('one\ntwo');
      await input.press('Enter');
      await expect(messages(page).last()).toContainText('ok');
      await expect(input).toHaveValue('');
    });
    expect(last).toBe('one\ntwo');
  });

  test('only the secret in a message is kept from the model', async ({ page }) => {
    let last;
    await withProvider(chat => { last = chat.at(-1).content; return { content: 'ok' }; }, async port => {
      await openAssistant(page, port);
      await ask(page, 'send traffic through http://bob:hunter2@proxy.test:81 please');
      await expect(messages(page).last()).toContainText('ok');
    });
    expect(last).toBe('send traffic through http://[REDACTED]@proxy.test:81 please');
  });
});
