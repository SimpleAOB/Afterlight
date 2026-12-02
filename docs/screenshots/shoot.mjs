// Renders the UI screenshots for the README and the landing page from the mock UI.
// Needs web/mock-art/ (node docs/screenshots/fetch-art.mjs) and Playwright.
// Run from the repo root: node docs/screenshots/shoot.mjs
import { createServer } from 'node:http';
import { readFile, copyFile } from 'node:fs/promises';
import { extname, join } from 'node:path';
import { createRequire } from 'node:module';
const { chromium } = createRequire(import.meta.url)('playwright');

const TYPES = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml', '.jpg': 'image/jpeg', '.png': 'image/png', '.json': 'application/json' };
const server = createServer(async (req, res) => {
  const p = decodeURIComponent(new URL(req.url, 'http://x').pathname);
  try {
    const body = await readFile(join('web', p === '/' ? 'index.html' : p));
    res.writeHead(200, { 'content-type': TYPES[extname(p)] || 'application/octet-stream' }).end(body);
  } catch { res.writeHead(404).end(); }
}).listen(0);
const base = `http://localhost:${server.address().port}/index.html`;

// name: [hash, width, height]
const SHOTS = {
  games: ['games', 1240, 800],
  clips: ['clips', 1440, 900],
  trim: ['crop', 1440, 900],
  share: ['live', 880, 860],
};
const OUT = 'docs/screenshots';
const SITE = 'screenshare/server/public';

// PW_CHANNEL=msedge uses the installed Edge instead of Playwright's own Chromium.
const browser = await chromium.launch({ channel: process.env.PW_CHANNEL || undefined });
for (const [name, [hash, w, h]] of Object.entries(SHOTS)) {
  const page = await browser.newPage({ viewport: { width: w, height: h }, deviceScaleFactor: 2 });
  await page.goto(`${base}#${hash}`);
  await page.waitForLoadState('networkidle');
  await page.evaluate(() => document.fonts.ready);
  await page.waitForTimeout(800);
  await page.screenshot({ path: `${OUT}/${name}.jpg`, type: 'jpeg', quality: 82 });
  await page.close();
  console.log(name);
}
await browser.close();
server.close();
// The landing page serves files from public/ by flat name.
await copyFile(`${OUT}/games.jpg`, `${SITE}/shot.jpg`);
for (const n of ['clips', 'trim', 'share']) await copyFile(`${OUT}/${n}.jpg`, `${SITE}/shot-${n}.jpg`);
