// Opens a page and posts from it: node browser.mjs <browser> <url>
import { createRequire } from 'node:module';
import { text } from 'node:stream/consumers';

const playwright = createRequire(new URL('../browser/', import.meta.url))('@playwright/test');
const [name, url] = process.argv.slice(2);
const browser = await playwright[name].launch({ proxy: { server: process.env.http_proxy } });
try {
  // Each browser keeps its trusted certificates in another place.
  const page = await browser.newPage({ ignoreHTTPSErrors: true });
  await page.goto(url);
  const post = async ([url, body]) => (await fetch(url, { method: 'POST', body })).text();
  process.stdout.write(await page.evaluate(post, [url, await text(process.stdin)]));
} finally {
  await browser.close();
}
