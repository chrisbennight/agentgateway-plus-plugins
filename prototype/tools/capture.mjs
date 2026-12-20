// Captures every prototype screen in both themes and runs an automated WCAG
// 2.2 AA check (axe-core) on each, plus a short keyboard check.
//
//   cd prototype/tools && npm ci && npx playwright install chromium && npm run check
//
// Writes prototype/screenshots/*.png and prototype/screenshots/accessibility-report.{json,md}.
// Exits 1 if any screen has an accessibility violation or a script error.
import { mkdirSync, writeFileSync, rmSync, readFileSync, existsSync, statSync } from 'node:fs';
import { createServer } from 'node:http';
import { dirname, join, normalize, extname, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';
import { AxeBuilder } from '@axe-core/playwright';

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, '..');
const out = join(root, 'screenshots');

// Serve the prototype over local HTTP, as the companion will, so the page's
// content security policy applies and axe can read the style sheets.
const TYPES = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.svg': 'image/svg+xml', '.woff2': 'font/woff2', '.png': 'image/png' };
const server = createServer((req, res) => {
  const path = normalize(decodeURIComponent(new URL(req.url, 'http://x').pathname)).replace(/^([/\\])+/, '');
  const file = join(root, path);
  if (!file.startsWith(root + sep) || !existsSync(file) || !statSync(file).isFile()) { res.writeHead(404); res.end(); return; }
  res.writeHead(200, { 'content-type': TYPES[extname(file)] || 'application/octet-stream' });
  res.end(readFileSync(file));
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const base = `http://127.0.0.1:${server.address().port}`;
const indexUrl = `${base}/index.html`;
const signInUrl = `${base}/sign-in.html`;

// Each entry: file name, URL builder, optional action after load, viewport width.
const screens = [
  { name: '01-sign-in', url: (t) => `${signInUrl}?theme=${t}` },
  { name: '02-overview', url: (t) => `${indexUrl}?role=admin&theme=${t}#/overview` },
  { name: '03-spending', url: (t) => `${indexUrl}?role=admin&theme=${t}#/spending`, act: async (p) => { await p.click('summary'); } },
  { name: '04-budgets', url: (t) => `${indexUrl}?role=admin&theme=${t}#/budgets` },
  { name: '05-budgets-change-drawer', viewportOnly: true, url: (t) => `${indexUrl}?role=admin&theme=${t}#/budgets`, act: async (p) => { await p.click('[data-id="b-support-d"]'); await p.fill('#limit', '60.00'); await p.dispatchEvent('#limit', 'input'); } },
  { name: '06-people-teams', url: (t) => `${indexUrl}?role=admin&theme=${t}#/people` },
  { name: '07-people-users', url: (t) => `${indexUrl}?role=admin&theme=${t}#/people`, act: async (p) => { await p.click('[data-tab="users"]'); } },
  { name: '08-team-detail', url: (t) => `${indexUrl}?role=admin&theme=${t}#/people/team/ml-platform` },
  { name: '09-models', url: (t) => `${indexUrl}?role=admin&theme=${t}#/models` },
  { name: '10-prices', url: (t) => `${indexUrl}?role=admin&theme=${t}#/prices` },
  { name: '11-prices-past-date', url: (t) => `${indexUrl}?role=finance&theme=${t}#/prices`, act: async (p) => { await p.fill('#price-date', '2026-10-15'); await p.dispatchEvent('#price-date', 'change'); } },
  { name: '12-price-route-timeline', url: (t) => `${indexUrl}?role=admin&theme=${t}#/prices/route/local--llama-3.3-70b` },
  { name: '13-price-proposals', url: (t) => `${indexUrl}?role=admin&theme=${t}#/proposals`, act: async (p) => { await p.check('[data-id="P-1042"][data-action="select-proposal"]'); } },
  { name: '14-propose-price-drawer', viewportOnly: true, url: (t) => `${indexUrl}?role=admin&theme=${t}#/unpriced`, act: async (p) => { await p.click('[data-action="propose"][data-kind="audio_seconds"]'); } },
  { name: '15-price-sources', url: (t) => `${indexUrl}?role=admin&theme=${t}#/sources` },
  { name: '16-unpriced-usage', url: (t) => `${indexUrl}?role=admin&theme=${t}#/unpriced` },
  { name: '17-audit-log', url: (t) => `${indexUrl}?role=admin&theme=${t}#/audit` },
  { name: '18-audit-request-trail', url: (t) => `${indexUrl}?role=admin&theme=${t}#/audit/request/req_7Hq2LmA9` },
  { name: '19-tool-reviews', url: (t) => `${indexUrl}?role=admin&theme=${t}#/tool-reviews` },
  { name: '20-tool-review-comparison', url: (t) => `${indexUrl}?role=admin&theme=${t}#/tool-reviews/tr-github-cpr` },
  { name: '21-change-history', url: (t) => `${indexUrl}?role=admin&theme=${t}#/history` },
  { name: '22-access', url: (t) => `${indexUrl}?role=admin&theme=${t}#/access` },
  { name: '23-my-usage-developer', url: (t) => `${indexUrl}?role=developer&theme=${t}#/my-usage` },
  { name: '24-system-health', url: (t) => `${indexUrl}?role=admin&theme=${t}#/health` },
  { name: '25-overview-team-lead', url: (t) => `${indexUrl}?role=lead&theme=${t}#/overview` },
  { name: '26-team-lead-refused-other-team', url: (t) => `${indexUrl}?role=lead&theme=${t}#/people/team/research` },
  { name: '27-finance-refused-access', url: (t) => `${indexUrl}?role=finance&theme=${t}#/access` },
  { name: '28-confirm-dialog', viewportOnly: true, url: (t) => `${indexUrl}?role=admin&theme=${t}#/proposals`, act: async (p) => { await p.click('[data-action="approve"][data-id="P-1042"]'); } },
  { name: '29-state-empty', url: (t) => `${indexUrl}?role=admin&theme=${t}&state=empty#/budgets` },
  { name: '30-state-loading', url: (t) => `${indexUrl}?role=admin&theme=${t}&state=loading#/audit` },
  { name: '31-state-error', url: (t) => `${indexUrl}?role=admin&theme=${t}&state=error#/proposals` },
  { name: '32-plain-fills', url: (t) => `${indexUrl}?role=admin&theme=${t}&fills=plain#/budgets` },
  { name: '33-tablet-overview', width: 768, url: (t) => `${indexUrl}?role=admin&theme=${t}#/overview` },
  { name: '34-tablet-prices', width: 768, url: (t) => `${indexUrl}?role=admin&theme=${t}#/prices` },
];

rmSync(out, { recursive: true, force: true });
mkdirSync(out, { recursive: true });

const browser = await chromium.launch();
const results = [];
let failures = 0;

for (const theme of ['light', 'dark']) {
  for (const s of screens) {
    const context = await browser.newContext({ viewport: { width: s.width || 1440, height: 900 }, colorScheme: theme, reducedMotion: 'reduce' });
    const page = await context.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(String(e)));
    page.on('console', (m) => { if (m.type() === 'error') errors.push(m.text()); });
    await page.goto(s.url(theme));
    await page.evaluate(() => document.fonts.ready);
    if (s.act) await s.act(page);
    await page.waitForTimeout(150);
    const file = `${s.name}-${theme}.png`;
    // Drawers and dialogs are fixed to the window, so capture the window only.
    await page.screenshot({ path: join(out, file), fullPage: !s.viewportOnly });
    const axe = await new AxeBuilder({ page })
      .withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'])
      .analyze();
    const violations = axe.violations.map((v) => ({ id: v.id, impact: v.impact, help: v.help, nodes: v.nodes.map((n) => n.target.join(' ')).slice(0, 5), count: v.nodes.length }));
    if (violations.length || errors.length) failures += 1;
    results.push({ screen: s.name, theme, width: s.width || 1440, screenshot: file, passes: axe.passes.length, incomplete: axe.incomplete.length, violations, errors });
    await context.close();
  }
}

// Keyboard check: skip link first, drawer opens from the keyboard, Escape
// closes it and returns focus, and focus is always visibly outlined.
const keyboard = [];
{
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await context.newPage();
  await page.goto(`${indexUrl}?role=admin&theme=light#/budgets`);
  await page.keyboard.press('Tab');
  const first = await page.evaluate(() => document.activeElement.textContent.trim());
  keyboard.push({ check: 'First Tab reaches "Skip to content"', ok: first === 'Skip to content', got: first });
  await page.keyboard.press('Enter');
  const inMain = await page.evaluate(() => document.activeElement.id === 'main' || location.hash === '#main');
  keyboard.push({ check: 'Skip link moves to the main content', ok: inMain });
  await page.goto(`${indexUrl}?role=admin&theme=light#/budgets`);
  await page.focus('[data-id="b-support-d"]');
  await page.keyboard.press('Enter');
  const drawerOpen = await page.evaluate(() => !!document.querySelector('.drawer') && document.activeElement.id === 'limit');
  keyboard.push({ check: 'Enter on "Change" opens the drawer with focus in the limit field', ok: drawerOpen });
  await page.keyboard.press('Escape');
  const restored = await page.evaluate(() => !document.querySelector('.drawer') && document.activeElement.dataset.id === 'b-support-d');
  keyboard.push({ check: 'Escape closes the drawer and returns focus to the button', ok: restored });
  let visible = true;
  for (let i = 0; i < 25; i += 1) {
    await page.keyboard.press('Tab');
    // Focus passes through the browser's own controls after the last element; skip that stop.
    const outline = await page.evaluate(() => { const el = document.activeElement; if (el === document.body) return true; const st = getComputedStyle(el); return st.outlineStyle !== 'none' && parseFloat(st.outlineWidth) >= 2; });
    if (!outline) visible = false;
  }
  keyboard.push({ check: 'The next 25 Tab stops on the page all show a 2 px focus outline', ok: visible });
  await context.close();
}
await browser.close();
server.close();
const kbFail = keyboard.filter((k) => !k.ok).length;

writeFileSync(join(out, 'accessibility-report.json'), `${JSON.stringify({ standard: 'WCAG 2.2 AA via axe-core tags wcag2a, wcag2aa, wcag21a, wcag21aa, wcag22aa', results, keyboard }, null, 2)}\n`);
const lines = [
  '# Accessibility report',
  '',
  'Generated by `prototype/tools/capture.mjs` with axe-core (tags wcag2a, wcag2aa, wcag21a, wcag21aa, wcag22aa) in headless Chromium.',
  'Automated checks find about a third of WCAG problems; colour contrast of the tokens is verified separately in `docs/design-system/contrast-report.txt`.',
  '',
  `Screens checked: ${results.length} (${screens.length} screens and states, light and dark). Screens with violations or script errors: ${failures}. Keyboard checks failed: ${kbFail}.`,
  '',
  '| Screen | Theme | Width | Rules passed | Needs manual review | Violations | Script errors |',
  '|---|---|---|---|---|---|---|',
  ...results.map((r) => `| ${r.screen} | ${r.theme} | ${r.width} | ${r.passes} | ${r.incomplete} | ${r.violations.length ? r.violations.map((v) => `${v.id} (${v.count})`).join(', ') : 'None'} | ${r.errors.length || 'None'} |`),
  '',
  '## Keyboard',
  '',
  ...keyboard.map((k) => `- ${k.ok ? 'Pass' : 'Fail'}: ${k.check}`),
  '',
  '"Needs manual review" counts axe results it could not decide automatically, mostly contrast of text over hatched or semi-transparent fills; the token pairs behind them pass in the contrast report.',
  '',
];
writeFileSync(join(out, 'accessibility-report.md'), lines.join('\n'));
for (const r of results) if (r.violations.length || r.errors.length) console.log(r.screen, r.theme, JSON.stringify(r.violations), r.errors);
console.log(`screens ${results.length}, failing ${failures}, keyboard failures ${kbFail}`);
process.exit(failures || kbFail ? 1 : 0);
