// @ts-check
const { test, expect } = require('@playwright/test');

test.describe('Dialogs and downloads', () => {
  test('shortcuts dialog closes with Escape', async ({ page }) => {
    await page.goto('/');
    await page.getByTitle('Keyboard shortcuts · ?').click();
    await expect(page.getByRole('heading', { name: 'Keyboard shortcuts' })).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.getByRole('heading', { name: 'Keyboard shortcuts' })).toHaveCount(0);
  });

  test('shortcuts button opens dialog', async ({ page }) => {
    await page.goto('/');
    await page.getByTitle('Keyboard shortcuts · ?').click();
    await expect(page.getByRole('heading', { name: 'Keyboard shortcuts' })).toBeVisible();
    await expect(page.getByText('Focus search')).toHaveCount(2);
  });

  test('export button opens a menu and closes it again', async ({ page }) => {
    await page.goto('/');
    const button = page.getByTitle('Export as HAR');
    await button.click();
    await expect(page.getByRole('menuitem')).toHaveCount(2);
    await expect(button).toHaveAttribute('aria-expanded', 'true');
    await button.click();
    await expect(page.getByRole('menu')).toHaveCount(0);
  });

  test('confirm dialogs show names as text and close on Escape', async ({ page }) => {
    await page.goto('/');
    await page.evaluate(() => { window['confirmAction']('Delete "<img id=injected>"?', 'Delete'); });
    const dialog = page.getByRole('alertdialog');
    await expect(dialog).toContainText('<img id=injected>');
    await expect(page.locator('#injected')).toHaveCount(0);
    await expect(dialog.getByRole('button', { name: 'Cancel' })).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(dialog).toHaveCount(0);
  });

  test('rule form dialog can open and cancel', async ({ page }) => {
    await page.goto('/');
    await page.getByRole('button', { name: 'Rules', exact: true }).click();
    await page.getByRole('button', { name: /Add rule/ }).click();
    await expect(page.getByRole('heading', { name: 'New rule set' })).toBeVisible();
    await page.getByRole('button', { name: 'Cancel' }).click();
    await expect(page.getByRole('heading', { name: 'New rule set' })).toHaveCount(0);
  });

  test('confirm dialog closes when cancelled', async ({ page }) => {
    await page.goto('/');
    await page.getByTitle('Clear all sessions').click();
    await expect(page.getByRole('heading', { name: 'Clear all captured sessions?' })).toBeVisible();
    await page.getByRole('button', { name: 'Cancel' }).click();
    await expect(page.getByRole('heading', { name: 'Clear all captured sessions?' })).toHaveCount(0);
  });
});
