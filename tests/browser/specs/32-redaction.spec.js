// @ts-check
const { test, expect } = require('@playwright/test');
const cases = require('../../redaction-cases.json');

test('the redacted view follows the rules shared with exports', async ({ page }) => {
  await page.goto('/');
  await page.waitForFunction(() => 'redactBodyText' in window);
  for (const { name, input, expected } of cases) {
    const actual = await page.evaluate(
      text => window['redactBodyText'](text).replaceAll(window['REDACTED'], '[redacted]'), input);
    expect(actual, name).toBe(expected);
  }
});
