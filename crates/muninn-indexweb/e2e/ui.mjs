// DOM tests for the indexweb page: node crates/muninn-indexweb/e2e/ui.mjs
// Serves src/index.html with a mocked /api (Playwright route interception), so it needs only
// playwright-core and a Chromium: PLAYWRIGHT_DIR (node_modules holding playwright-core) and
// CHROMIUM (default /usr/bin/chromium). SHOTS=dir saves a screenshot per case.
import { createRequire } from 'module';
import fs from 'fs';
import path from 'path';
import { fileURLToPath } from 'url';

const require = createRequire(process.env.PLAYWRIGHT_DIR || process.env.HOME + '/.local/share/family/e2e-tooling/node_modules/');
const { chromium } = require('playwright-core');
const here = path.dirname(fileURLToPath(import.meta.url));
const PAGE = fs.readFileSync(process.env.PAGE_FILE || path.join(here, '../src/index.html'), 'utf8');
const SHOTS = process.env.SHOTS || '';
const BASE = 'http://ix.test/';
const TOKEN = 'test-token-0123456789';
const SCIP = 'rust-analyzer cargo muninn-indexweb 0.1.0 ';

const REPOS = [
  { name: 'alpha', loaded: true, enabled: true, registered: true, scip: false, chunks: 10, embedded: 5, symbols: 3,
    branches: [{ name: 'main', files: 4, indexed_sha: 'aaaaaaa111', head_sha: 'aaaaaaa111', stale: false },
               { name: 'dev', files: 3, indexed_sha: '1234567aaa', head_sha: '89abcdefff', stale: true }] },
  { name: 'bifrost-os', loaded: true, enabled: true, registered: true, scip: true, chunks: 4, embedded: 4, symbols: 1,
    branches: [{ name: 'integration', files: 2, indexed_sha: 'b', head_sha: 'b', stale: false }, { name: 'main', files: 2, indexed_sha: 'c', head_sha: 'c', stale: false }] },
  { name: 'gamma', loaded: false, enabled: false, registered: false, scip: true, chunks: 0, embedded: 0, symbols: 0, branches: [] },
];
const READY = () => ({
  epoch: 1000, repos: 47, loaded: 40, to_load: 40, last_index_lag_ms: 628, embed_pending: 7, embed_failed: 1, stale: 3, missing: [],
  pushes: 2, cache_hits: 1, cache_size: 2,
  index_cache: { resident: 40, known: 47, budget_bytes: 1258291200, resident_bytes: 509094541, loads: 47, evictions: 0 },
  ingest: { active: { repo: 'alpha', branch: 'main', kind: 'push', done: 10, total: 110, elapsed_ms: 3000 }, queue: [{ repo: 'bifrost-os', branch: 'main' }, { repo: 'gamma', branch: 'main' }],
            files_per_min: 120, eta_s: 50, queued: true, queued_jobs: 2, active_repo: 'alpha', files_done: 10, files_total: 110 },
  queues: { embed: { query: { waiting: 0, avg_wait_ms: 2, served: 5 } } },
});
const WIDE = Array.from({ length: 6 }, (_, i) => i === 2 ? 'let x = "' + 'w'.repeat(600) + '";' : 'line ' + (i + 1)).join('\n') + '\n';
const sleep = ms => new Promise(r => setTimeout(r, ms));

function mock(page, st) {
  st.searches = []; st.calls = {}; st.ready = st.ready || READY();
  return page.route('**/*', async route => {
    const u = new URL(route.request().url());
    if (u.pathname === '/') return route.fulfill({ contentType: 'text/html', body: PAGE });
    if (!u.pathname.startsWith('/api/')) return route.fulfill({ status: 404, body: '' });
    const name = u.pathname.slice(5), p = Object.fromEntries(u.searchParams);
    st.calls[name] = (st.calls[name] || 0) + 1;
    if (route.request().headers().authorization !== 'Bearer ' + TOKEN)
      return route.fulfill({ status: 401, contentType: 'application/json', body: '{"error":"viewer token required","status":401}' });
    const json = (v, status = 200) => route.fulfill({ status, contentType: 'application/json', body: JSON.stringify(v) });
    if (name === 'repos') return json({ repos: REPOS });
    if (name === 'readyz') return json(st.ready);
    if (name === 'metrics') return route.fulfill({ contentType: 'text/plain', body: '# HELP x\nmuninn_ingest_files_total 50721\nmuninn_embed_seconds_bucket{lane="query",le="1"} 3\nmuninn_embed_seconds_sum{lane="query"} 3\nmuninn_embed_seconds_count{lane="query"} 2\n' });
    if (name === 'search') {
      st.searches.push(p);
      if (p.mode === 'semantic') await sleep(800);
      const hit = (path, score, line) => ({ repo: 'alpha', branch: 'main', path, start_line: line, end_line: line + 1, score, symbol: 'f', kind: 'function_item', snippet: 'fn f()' });
      return json({ mode: p.mode, hits: [hit(p.q + '.' + p.mode + '.rs', 0.0328, 3), hit('second.rs', 0.0164, 1)], busy_repos: [] });
    }
    if (name === 'symbol') {
      const def = { repo: 'alpha', path: 'src/lib.rs', start_line: 24, end_line: 31, kind: 'function', name: p.name, symbol: SCIP + 'token_matches().' };
      if (p.kind === 'refs') return json({ definitions: [def], references: [
        { repo: 'alpha', path: 'src/lib.rs', line: 39, col: 25, symbol: SCIP + 'token_matches().' },
        { repo: 'alpha', path: 'src/lib.rs', line: 113, col: 16, symbol: SCIP + 'tests/token_compare().' }] });
      if (p.kind === 'callers') return json({ definitions: [def], callers: [{ repo: 'alpha', path: 'src/lib.rs', line: 39, caller: SCIP + 'impl#[' + String.fromCharCode(96) + 'App' + String.fromCharCode(96) + ']auth().', caller_name: 'auth' }] });
      return json({ definitions: [def] });
    }
    if (name === 'file') {
      if (p.path === 'missing.rs') return json({ error: 'file: not found', status: 404 }, 404);
      if (p.path === 'bin.dat') return route.fulfill({ contentType: 'text/plain', body: 'PK\u0003\u0004\u0000\u0000��\u0001\u0002binary' });
      if (p.path === 'wide.rs') return route.fulfill({ contentType: 'text/plain', body: WIDE });
      return route.fulfill({ contentType: 'text/plain', body: Array.from({ length: 40 }, (_, i) => 'line ' + (i + 1)).join('\n') + '\n' });
    }
    return json({ error: 'unknown' }, 404);
  });
}

const results = [];
let failed = 0;
function check(test, name, ok, detail) {
  results.push({ test, name, ok: !!ok, detail });
  if (!ok) failed++;
  console.log((ok ? 'ok   ' : 'FAIL ') + test + ': ' + name + (ok || detail === undefined ? '' : '  -- ' + JSON.stringify(detail)));
}

const browser = await chromium.launch({ executablePath: process.env.CHROMIUM || '/usr/bin/chromium', headless: true });
async function open(opts = {}) {
  const ctx = await browser.newContext({ viewport: opts.viewport || { width: 1280, height: 800 } });
  if (opts.token !== false) await ctx.addInitScript(t => localStorage.setItem('ixweb_token', t), TOKEN);
  const page = await ctx.newPage();
  const st = { errors: [] };
  page.on('pageerror', e => st.errors.push(String(e)));
  await mock(page, st);
  return { ctx, page, st };
}
const text = (page, s) => page.locator(s).innerText();
async function shot(page, n) { if (SHOTS) await page.screenshot({ path: path.join(SHOTS, n + '.png') }); }
async function hits(page) { await page.waitForFunction(() => !/Searching/.test(document.querySelector('#out-search').innerText)); return text(page, '#out-search'); }
async function runCase(name, fn) {
  const c = await open(name === 'auth' ? { token: false } : name === 'mobile' ? { viewport: { width: 390, height: 800 } } : {});
  try { await fn(c.page, c.st); } catch (e) { check(name, 'threw', false, String(e).slice(0, 300)); }
  check(name, 'no page errors', !c.st.errors.length, c.st.errors);
  await c.ctx.close();
}

await runCase('race', async (page, st) => {
  await page.goto(BASE);
  await page.fill('#q', 'q');
  await page.selectOption('#mode', 'semantic');
  await page.selectOption('#mode', 'lexical');
  await sleep(1300);
  const t = await text(page, '#out-search');
  check('race', 'newest (lexical) results shown', t.includes('q.lexical.rs') && !t.includes('q.semantic.rs'), t);
  check('race', 'both requests were sent', st.searches.length === 2, st.searches);
  await shot(page, 'after-21-race');
});

await runCase('history', async (page) => {
  await page.goto(BASE);
  await page.fill('#q', 'first'); await page.press('#q', 'Enter'); await hits(page);
  await page.fill('#q', 'second'); await page.press('#q', 'Enter'); await hits(page);
  await page.click('#out-search .hit');
  await page.waitForSelector('#src .ln');
  await page.goBack();
  await page.waitForSelector('#browse:not([hidden])');
  check('history', 'Back returns to the second search', (await page.inputValue('#q')) === 'second' && (await text(page, '#out-search')).includes('second.hybrid.rs'));
  await page.goBack();
  await page.waitForFunction(() => document.querySelector('#q').value === 'first');
  check('history', 'Back again returns to the first search', (await hits(page)).includes('first.hybrid.rs'));
  check('history', 'still in the app', page.url().startsWith(BASE));
  await page.goForward(); await page.waitForFunction(() => document.querySelector('#q').value === 'second');
  check('history', 'Forward works', true);
  await page.click('#out-search .hit'); await page.waitForSelector('#src .ln');
  await page.click('#back'); await page.waitForSelector('#browse:not([hidden])');
  check('history', 'the Back button returns to the search', (await page.inputValue('#q')) === 'second');
  await shot(page, 'after-history-back');
});

await runCase('auth', async (page, st) => {
  let n = 0;
  page.on('dialog', d => { n++; if (n === 1) d.dismiss(); else d.accept(TOKEN); });
  await page.goto(BASE);
  await page.waitForFunction(() => /token/i.test(document.querySelector('#rlist').innerText));
  check('auth', 'cancelled prompt leaves a sign-in hint', /Enter token/.test(await text(page, '#rlist')));
  await shot(page, 'after-01-notoken');
  await page.fill('#q', 'x'); await page.press('#q', 'Enter');
  await page.waitForFunction(() => document.querySelector('#rlist').innerText.includes('bifrost-os'));
  check('auth', 'repo list loads after the token is entered later', (await text(page, '#rlist')).includes('alpha'));
  check('auth', 'search ran with the token', (await hits(page)).includes('x.hybrid.rs'));
  await page.waitForFunction(() => /resident/.test(document.querySelector('#status').innerText));
  check('auth', 'status line follows', true);
  await shot(page, 'after-03-token-later');
});

await runCase('status', async (page, st) => {
  await page.goto(BASE);
  await page.waitForFunction(() => /resident/.test(document.querySelector('#status').innerText));
  const t = await text(page, '#status');
  for (const s of ['40/47 repos resident', 'indexing alpha@main 10/110', '120 files/min', 'ETA 50 s', '2 queued', '7 embeds pending', '3 stale', 'lag 628 ms'])
    check('status', 'status shows ' + s, t.includes(s), t);
  check('status', 'no "47 repos loaded"', !t.includes('repos loaded'), t);
  await page.click('#status');
  await page.waitForFunction(() => /ingest_files_total/.test(document.querySelector('#stats').innerText));
  const p = await text(page, '#stats');
  for (const s of ['Index cache', '486 MB of 1200 MB', 'bifrost-os@main, gamma@main', '7 pending, 1 failed', 'ingest_files_total', 'embed_seconds{lane=query}'])
    check('status', 'panel shows ' + s, p.includes(s), p);
  await shot(page, 'after-status-panel');
  const before = st.calls.repos;
  st.ready = { ...READY(), epoch: 2000 };
  await page.waitForFunction(() => /restarted/.test(document.querySelector('#status').innerText), null, { timeout: 8000 });
  check('status', 'epoch change shows "indexd restarted"', true);
  await sleep(300);
  check('status', 'and reloads the repo list', st.calls.repos > before, st.calls);
});

await runCase('badmode', async (page, st) => {
  await page.goto(BASE + '#q=x&mode=bogus&tab=a8');
  await hits(page);
  check('badmode', 'mode falls back to hybrid', (await page.inputValue('#mode')) === 'hybrid');
  const n = await text(page, '#note');
  check('badmode', 'friendly note', n.includes('Unknown mode "bogus", using hybrid') && n.includes('Unknown tab "a8"'), n);
  check('badmode', 'request used hybrid', st.searches[0] && st.searches[0].mode === 'hybrid', st.searches);
  check('badmode', 'no deserialize error', !(await page.content()).includes('deserialize'));
  await shot(page, 'after-10-deeplink-badmode');
});

await runCase('badrepo', async (page) => {
  await page.goto(BASE + '#q=x&repo=nosuch');
  await hits(page);
  const n = await text(page, '#note');
  check('badrepo', 'unknown repo is warned about', n.includes('Unknown repo: nosuch'), n);
  await page.goto(BASE + '#file=nosuch:a.rs:1');
  await page.waitForFunction(() => /Unknown repo/.test(document.querySelector('#src').innerText));
  check('badrepo', 'file link with unknown repo explains', true);
  await shot(page, 'after-10-deeplink-repo-unknown');
});

await runCase('binary', async (page) => {
  await page.goto(BASE + '#file=alpha:bin.dat:0&b=main');
  await page.waitForFunction(() => !/Loading/.test(document.querySelector('#src').innerText));
  const t = await text(page, '#src');
  check('binary', 'binary notice instead of garbage', t.includes('Binary file') && !t.includes('PK'), t);
  await page.click('#src button');
  check('binary', 'Show anyway renders it', (await text(page, '#src')).includes('binary'));
  await page.goto(BASE + '#file=alpha:a.rs:1&b=main');
  await page.waitForSelector('#src .ln');
  check('binary', 'text files still render', (await page.locator('#src .ln').count()) === 40);
  await shot(page, 'after-24-binary');
});

await runCase('hscroll', async (page) => {
  await page.goto(BASE + '#file=alpha:wide.rs:2&end=3&b=main');
  await page.waitForSelector('#src .ln.h');
  const m = await page.evaluate(() => { const s = document.querySelector('#src'); s.scrollLeft = 99999; const h = document.querySelector('.ln.h'); return { band: h.getBoundingClientRect().right - s.getBoundingClientRect().left + s.scrollLeft, sw: s.scrollWidth, cw: s.clientWidth }; });
  check('hscroll', 'highlight spans the scroll width', m.sw > m.cw && m.band >= m.sw - 1, m);
  await shot(page, 'after-25-hscroll');
});

await runCase('fileerror', async (page) => {
  await page.goto(BASE + '#file=alpha:missing.rs:1&b=live');
  await page.waitForFunction(() => /HTTP 404/.test(document.querySelector('#src').innerText));
  const t = await text(page, '#src');
  check('fileerror', 'JSON error message shown', t.includes('file: not found (HTTP 404)') && t.includes('alpha @ live'), t);
  const pad = await page.evaluate(() => parseFloat(getComputedStyle(document.querySelector('#src .msg')).paddingLeft));
  check('fileerror', 'error text is padded', pad >= 8, pad);
  await page.goto(BASE + '#file=alpha:a.rs:90&b=main');
  await page.waitForFunction(() => /past the end/.test(document.querySelector('#src').innerText));
  check('fileerror', 'out-of-range line is explained', true);
  await shot(page, 'after-10-deeplink-file-missing');
});

await runCase('mobile', async (page) => {
  await page.goto(BASE);
  await page.waitForSelector('#rlist .item >> nth=2', { state: 'attached' });
  await page.click('#menu');
  const m = await page.evaluate(() => ({ open: document.querySelector('nav').classList.contains('open'), top: document.querySelector('nav').getBoundingClientRect().top, hb: document.querySelector('header').getBoundingClientRect().bottom }));
  check('mobile', 'drawer starts below the header', m.open && m.top >= m.hb - 0.5, m);
  await shot(page, 'after-13-mobile-menu');
  await page.mouse.click(370, 500);
  check('mobile', 'outside tap closes the drawer', !(await page.evaluate(() => document.querySelector('nav').classList.contains('open'))));
  await page.click('#menu'); await page.click('#rlist .item >> nth=1');
  check('mobile', 'picking a repo closes the drawer', !(await page.evaluate(() => document.querySelector('nav').classList.contains('open'))));
});

await runCase('refs', async (page) => {
  await page.goto(BASE + '#q=token_matches&tab=sym&kind=refs');
  await page.waitForFunction(() => /References/.test(document.querySelector('#out-sym').innerText));
  const t = await text(page, '#out-sym');
  check('refs', 'no raw SCIP symbols', !t.includes('rust-analyzer cargo'), t);
  check('refs', 'readable names with path and line', t.includes('tests::token_compare()') && t.includes('alpha / src/lib.rs:113'), t);
  await shot(page, 'after-08-sym-refs');
  await page.selectOption('#kind', 'callers');
  await page.waitForFunction(() => /Callers/.test(document.querySelector('#out-sym').innerText));
  check('refs', 'callers named readably', (await text(page, '#out-sym')).includes('in App::auth()'), await text(page, '#out-sym'));
});

await runCase('tabs', async (page, st) => {
  await page.goto(BASE);
  await page.fill('#q', 'keep'); await page.press('#q', 'Enter'); await hits(page);
  await page.click('.tabs button[data-t=sym]');
  await page.waitForFunction(() => /Definitions|No symbol|keep/.test(document.querySelector('#out-sym').innerText));
  check('tabs', 'symbols tab runs the same query', (await page.inputValue('#q')) === 'keep');
  const n = st.searches.length;
  await page.click('.tabs button[data-t=search]');
  check('tabs', 'search results are kept', (await text(page, '#out-search')).includes('keep.hybrid.rs'));
  check('tabs', 'and not re-fetched', st.searches.length === n, st.searches.length);
});

await runCase('scores', async (page) => {
  await page.goto(BASE + '#q=s');
  await hits(page);
  const m = await page.locator('#out-search .hit .m').allInnerTexts();
  check('scores', 'rank and score relative to the top hit', /^#1\s+1\.00/.test(m[0]) && /^#2\s+0\.50/.test(m[1]), m);
});

await runCase('features', async (page, st) => {
  await page.goto(BASE + '#q=feat');
  await hits(page);
  const side = await text(page, '#rlist');
  check('features', 'flags: not loaded, disabled, unregistered', /gamma\s*not loaded\s*disabled\s*unregistered/.test(side), side);
  check('features', 'flags: no SCIP, stale', /alpha\s*no SCIP\s*stale/.test(side), side);
  await page.click('#rlist .item >> text=alpha');
  await hits(page);
  check('features', 'branches with SHAs for the selected repo', (await text(page, '#rlist')).includes('dev 1234567 (head 89abcde, stale)'));
  const opts = await page.locator('#branch option').allInnerTexts();
  check('features', 'branch picker lists the repo branches', !(await page.locator('#branch').isHidden()) && opts.includes('dev') && opts.includes('main'), opts);
  await page.selectOption('#branch', 'dev'); await hits(page);
  let last = st.searches.at(-1);
  check('features', 'branch and repo sent', last.branch === 'dev' && last.repo === 'alpha', last);
  await page.click('#filters');
  await page.fill('#path', 'src/**'); await page.fill('#ck', 'function_item'); await page.fill('#ex', '**/tests/**,*.md'); await page.fill('#ctx', '3');
  await page.press('#path', 'Enter'); await hits(page);
  last = st.searches.at(-1);
  check('features', 'path, kind, exclude, context sent', last.path === 'src/**' && last.kind === 'function_item' && last.exclude === '**/tests/**,*.md' && last.context === '3', last);
  check('features', 'filters survive in the URL', page.url().includes('ctx=3') && page.url().includes('ck=function_item'));
  await page.check('#rlist .item:has-text("bifrost-os") input'); await hits(page);
  last = st.searches.at(-1);
  check('features', 'multi-select sends a comma list', last.repo === 'alpha,bifrost-os' && !last.branch, last);
  await shot(page, 'after-features');
  await page.fill('#rf', 'bif');
  const rows = await page.locator('#rlist .item').allInnerTexts();
  check('features', 'sidebar filter', rows.length === 2 && rows[1].startsWith('bifrost-os'), rows);
  await page.reload(); await hits(page);
  check('features', 'state restored from the URL', (await page.inputValue('#ctx')) === '3' && (await page.inputValue('#path')) === 'src/**');
});

await browser.close();
if (SHOTS) fs.writeFileSync(path.join(SHOTS, 'ui-results.json'), JSON.stringify(results, null, 1));
console.log(failed ? failed + ' failed of ' + results.length : 'all ' + results.length + ' checks passed');
process.exit(failed ? 1 : 0);
