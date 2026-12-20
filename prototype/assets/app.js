// Dashboard prototype: renders every screen from sample data. No framework,
// no build step. Query parameters (kept across screens) control the review:
//   ?role=admin|lead|finance|developer   who is signed in
//   ?theme=system|light|dark              colour theme
//   ?fills=engraved|plain                 hatched or plain meter fills
//   ?state=empty|loading|error            show a list's empty, loading or error state
// Screens use hash routes, for example #/prices or #/audit/request/<id>.
(() => {
  'use strict';
  const D = window.SAMPLE;
  const ICONS = window.ICONS;
  const $ = (sel, root = document) => root.querySelector(sel);
  const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));

  // ---------- Review settings ----------
  const params = new URLSearchParams(location.search);
  const settings = {
    role: D.roles[params.get('role')] ? params.get('role') : 'admin',
    theme: params.get('theme') || localStorage.getItem('agw-theme') || 'system',
    fills: params.get('fills') === 'plain' ? 'plain' : 'engraved',
    demo: ['empty', 'loading', 'error'].includes(params.get('state')) ? params.get('state') : null,
  };
  const ui = { peopleTab: 'teams', budgetSort: 'pct', priceDate: '', selected: new Set(), spendBy: 'team', spendGrain: 'day' };

  function applyTheme() {
    const dark = settings.theme === 'dark'
      || (settings.theme === 'system' && matchMedia('(prefers-color-scheme: dark)').matches);
    document.documentElement.dataset.theme = dark ? 'dark' : 'light';
    document.documentElement.dataset.fills = settings.fills;
  }
  function writeSettings() {
    const p = new URLSearchParams(location.search);
    p.set('role', settings.role);
    p.set('theme', settings.theme);
    if (settings.fills === 'plain') p.set('fills', 'plain'); else p.delete('fills');
    if (settings.demo) p.set('state', settings.demo); else p.delete('state');
    history.replaceState(null, '', `${location.pathname}?${p.toString()}${location.hash}`);
    localStorage.setItem('agw-theme', settings.theme);
  }
  const role = () => D.roles[settings.role];
  const canChange = () => role().canChange;

  // ---------- Small helpers ----------
  const esc = (v) => String(v ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const icon = (name, cls = 'icon') => `<svg class="${cls}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false">${ICONS[name] || ''}</svg>`;
  const money = (n, digits = 2) => `$${Number(n).toLocaleString('en-US', { minimumFractionDigits: digits, maximumFractionDigits: digits })}`;
  const count = (n) => Number(n).toLocaleString('en-US');
  function rate(n) {
    if (n === null || n === undefined) return null;
    let s = Number(n).toFixed(4).replace(/0+$/, '');
    const decimals = (s.split('.')[1] || '').length;
    if (decimals < 2) s = Number(n).toFixed(2);
    return `$${s}`;
  }
  const kindLabel = (k) => (D.rateKinds.find((r) => r.key === k) || { label: k }).label;
  const kindUnit = (k) => (D.rateKinds.find((r) => r.key === k) || { unit: '' }).unit;
  const routeById = (id) => D.routes.find((r) => r.id === id);
  const pct = (b) => (b.spent / b.limit) * 100;

  // Shaped status lamps. The shape and the word carry the meaning; colour
  // repeats it. Copper "scheduled" is a calendar with a clock, crimson
  // "critical" is a stop octagon, so the two never depend on hue.
  const GLYPHS = {
    good: '<circle class="lamp" cx="8" cy="8" r="7.5"/><path class="mark" d="M4.8 8.3l2.2 2.2 4.3-4.7"/>',
    warning: '<path class="lamp" d="M8 .9c.4 0 .8.2 1 .6l6.6 11.7c.4.8-.1 1.8-1 1.8H1.4c-.9 0-1.4-1-1-1.8L7 1.5c.2-.4.6-.6 1-.6z"/><path class="mark" d="M8 5.6v3.9M8 12v.1"/>',
    critical: '<path class="lamp" d="M5.1.7h5.8l4.4 4.4v5.8l-4.4 4.4H5.1L.7 10.9V5.1z"/><path class="mark" d="M5.6 5.6l4.8 4.8M10.4 5.6l-4.8 4.8"/>',
    scheduled: '<rect class="lamp" x="1" y="2.6" width="14" height="12.6" rx="2.2"/><path class="lamp-stroke" d="M4.6.8v3.4M11.4.8v3.4"/><circle class="mark" cx="8" cy="9.4" r="3.6"/><path class="mark" d="M8 7.7v1.9l1.3.8"/>',
    pending: '<path class="lamp" d="M2.8.8h10.4v3L9.3 8l3.9 4.2v3H2.8v-3L6.7 8 2.8 3.8z"/><path class="mark" d="M5.4 13h5.2"/>',
    neutral: '<circle class="lamp" cx="8" cy="8" r="7.5"/><path class="mark" d="M4.6 8h6.8"/>',
  };
  const glyph = (kind) => `<svg viewBox="0 0 16 16" aria-hidden="true" focusable="false">${GLYPHS[kind]}</svg>`;
  const status = (kind, word) => `<span class="status status--${kind}">${glyph(kind)}<span>${esc(word)}</span></span>`;

  function budgetState(p) {
    if (p >= 100) return { kind: 'critical', word: 'Used up', fill: 'fill-critical' };
    if (p >= 80) return { kind: 'warning', word: 'Near limit', fill: 'fill-warning' };
    return { kind: null, word: '', fill: 'fill-normal' };
  }
  function meter(p, preview) {
    const st = budgetState(p);
    const w = Math.min(p, 100);
    let extra = '';
    if (preview !== undefined) extra = `<rect class="fill-preview" x="0" y="0.75" width="${Math.min(preview, 100).toFixed(2)}%" height="6.5" rx="3"/>`;
    return `<svg class="meter" viewBox="0 0 100 8" preserveAspectRatio="none" aria-hidden="true" focusable="false"><rect class="track" width="100" height="8" rx="4"/><rect class="${st.fill}" width="${w.toFixed(2)}" height="8" rx="4"/><line class="threshold" x1="80" x2="80" y1="-2" y2="10" vector-effect="non-scaling-stroke"/>${extra}</svg>`;
  }
  // A meter drawn with percentages of its own width, so it scales in any cell.
  function meterFluid(p, preview) {
    const st = budgetState(p);
    const w = Math.min(p, 100);
    const prev = preview !== undefined ? `<rect class="fill-preview" x="0" y="1" width="${Math.min(preview, 100).toFixed(2)}%" height="6" rx="3"/>` : '';
    return `<svg class="meter" aria-hidden="true" focusable="false"><rect class="track" width="100%" height="8" rx="4"/><rect class="${st.fill}" width="${w.toFixed(2)}%" height="8" rx="4"/><line class="threshold" x1="80%" x2="80%" y1="-2" y2="10"/>${prev}</svg>`;
  }
  function budgetWords(b) {
    const p = pct(b);
    const st = budgetState(p);
    return `${Math.round(p)}%${st.kind ? ` ${status(st.kind, st.word)}` : ''}`;
  }

  // ---------- Demo states for lists ----------
  function listState(html, { empty, emptyAction, what }) {
    if (settings.demo === 'loading') {
      return `<div class="skeleton" role="status" aria-label="Loading ${esc(what)}"><span></span><span></span><span></span><span></span><span></span></div>`;
    }
    if (settings.demo === 'error') {
      return `<div class="state" role="alert"><h3>${esc(what[0].toUpperCase() + what.slice(1))} could not load</h3><p>The companion did not answer within 10 seconds. Other screens still work. Try again; if it keeps failing, open System health to see which instance is down.</p><div><button class="btn" type="button" data-action="retry">Try again</button> <a class="btn ghost" href="#/health">Open System health</a></div></div>`;
    }
    if (settings.demo === 'empty') {
      return `<div class="state"><h3>${esc(empty[0])}</h3><p>${esc(empty[1])}</p>${emptyAction || ''}</div>`;
    }
    return html;
  }

  // ---------- Charts ----------
  function niceMax(v) {
    const pow = 10 ** Math.floor(Math.log10(v));
    const steps = [1, 2, 2.5, 5, 10];
    for (const s of steps) if (s * pow >= v) return s * pow;
    return 10 * pow;
  }
  // Path for a bar with a 4px rounded data end and a square baseline.
  function columnPath(x, y, w, h, r) {
    if (h <= 0) return '';
    const rr = Math.min(r, h, w / 2);
    return `M${x} ${y + h}V${y + rr}Q${x} ${y} ${x + rr} ${y}H${x + w - rr}Q${x + w} ${y} ${x + w} ${y + rr}V${y + h}Z`;
  }
  function stackedColumns(series, labels, { height = 260, title }) {
    const W = 760; const H = height; const left = 56; const right = 8; const top = 12; const bottom = 28;
    const totals = labels.map((_, i) => series.reduce((s, ser) => s + ser.values[i], 0));
    const max = niceMax(Math.max(...totals));
    const plotW = W - left - right; const plotH = H - top - bottom;
    const band = plotW / labels.length; const bw = Math.min(24, band * 0.6);
    let grid = '';
    for (let t = 0; t <= 4; t += 1) {
      const v = (max / 4) * t; const y = top + plotH - (v / max) * plotH;
      grid += `<line class="gridline" x1="${left}" x2="${W - right}" y1="${y}" y2="${y}"/><text class="axis-label" x="${left - 8}" y="${y + 4}" text-anchor="end">${money(v, 0)}</text>`;
    }
    let cols = '';
    labels.forEach((lab, i) => {
      const x = left + band * i + (band - bw) / 2;
      let yCursor = top + plotH; let segs = '';
      const nonZero = series.filter((s) => s.values[i] > 0);
      series.forEach((ser) => {
        const v = ser.values[i]; if (v <= 0) return;
        const h = (v / max) * plotH;
        const isTop = ser === nonZero[nonZero.length - 1];
        const gap = isTop ? 0 : 2; // 2px surface gap between stacked segments
        const y = yCursor - h;
        segs += isTop
          ? `<path class="bar ${ser.cls}" d="${columnPath(x, y, bw, h, 4)}"/>`
          : `<rect class="${ser.cls}" x="${x}" y="${y + gap}" width="${bw}" height="${Math.max(h - gap, 0)}"/>`;
        yCursor = y;
      });
      const label = `${lab}: total ${money(totals[i])}. ${series.map((s) => `${s.name} ${money(s.values[i])}`).join(', ')}`;
      cols += `<g class="col" tabindex="0" role="img" aria-label="${esc(label)}" data-tt="${esc(JSON.stringify({ t: lab, total: totals[i], rows: series.map((s) => [s.name, s.cls, s.values[i]]) }))}"><rect class="hit" x="${left + band * i}" y="${top}" width="${band}" height="${plotH}" rx="4"/>${segs}</g>`;
      if (i % 2 === 0 || labels.length <= 8) cols += `<text class="axis-label" x="${x + bw / 2}" y="${H - 8}" text-anchor="middle">${esc(lab)}</text>`;
    });
    return `<div class="chart"><svg viewBox="0 0 ${W} ${H}" aria-label="${esc(title)}" role="group">${grid}${cols}</svg></div>`;
  }
  function legend(series) {
    return `<ul class="legend" aria-label="Legend">${series.map((s) => `<li><span class="swatch ${s.cls}" aria-hidden="true"></span>${esc(s.name)}</li>`).join('')}</ul>`;
  }
  function hbars(rows, { cls = () => 's1', sub } = {}) {
    const max = Math.max(...rows.map((r) => r.value));
    return `<ul class="hbar-list">${rows.map((r) => {
      const w = (r.value / max) * 100;
      // Rounded at the data end, square at the baseline: the second rect
      // covers the rounding on the left half.
      return `<li class="${r.sub ? 'has-sub' : ''}"><span class="name">${esc(r.name)}${r.sub ? `<span class="muted">${esc(r.sub)}</span>` : ''}</span><span class="chart"><svg aria-hidden="true" focusable="false"><rect class="${cls(r)}" x="0" y="0" width="${w.toFixed(2)}%" height="14" rx="3"/><rect class="${cls(r)}" x="0" y="0" width="${(w / 2).toFixed(2)}%" height="14"/></svg></span><span class="num">${money(r.value)}</span></li>`;
    }).join('')}</ul>`;
  }
  function sparkline(values, label) {
    const W = 120; const H = 28; const max = Math.max(...values, 1);
    const pts = values.map((v, i) => [4 + (i * (W - 8)) / (values.length - 1), H - 4 - (v / max) * (H - 8)]);
    const d = pts.map((p, i) => `${i ? 'L' : 'M'}${p[0].toFixed(1)} ${p[1].toFixed(1)}`).join('');
    const last = pts[pts.length - 1];
    return `<span class="chart"><svg viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" role="img" aria-label="${esc(label)}"><path class="spark" d="${d}"/><circle class="spark-end" cx="${last[0]}" cy="${last[1]}" r="4"/></svg></span>`;
  }

  // ---------- Shared page pieces ----------
  function pageHeader(title, sub, actions = '', crumbs = '') {
    return `<header class="page-header"><div class="titles">${crumbs}<h1>${esc(title)}</h1>${sub ? `<p>${sub}</p>` : ''}</div>${actions ? `<div class="actions">${actions}</div>` : ''}</header>`;
  }
  const readOnlyNote = () => (canChange() ? '' : `<span class="readonly-note">${icon('info', 'icon sm')} Read only for ${esc(role().label.toLowerCase())}s</span>`);
  const actorIcon = (kind) => icon(kind === 'agent' ? 'bot' : kind === 'source' ? 'rss' : 'user');
  const sourceTag = (src) => {
    const map = { trusted: ['rss', 'Trusted list'], reviewed: ['shield-check', 'Reviewed'], manual: ['user', 'Set by a person'] };
    const [ic, word] = map[src.kind];
    return `<span class="tag">${icon(ic)}${word}</span>`;
  };
  function crumbs(items) {
    return `<nav class="crumbs" aria-label="Breadcrumb">${items.map(([href, label], i) => (i < items.length - 1 ? `<a href="${href}">${esc(label)}</a>${icon('chevron-right', 'icon sm')}` : `<span aria-current="page">${esc(label)}</span>`)).join('')}</nav>`;
  }

  // ---------- Screens ----------
  const SCREENS = [
    { path: 'overview', title: 'Overview', icon: 'layout-dashboard', group: 'Spending', roles: ['admin', 'lead', 'finance'], render: overview },
    { path: 'spending', title: 'Spending', icon: 'chart-column', group: 'Spending', roles: ['admin', 'lead', 'finance'], render: spending },
    { path: 'budgets', title: 'Budgets', icon: 'wallet', group: 'Spending', roles: ['admin', 'lead', 'finance'], render: budgets },
    { path: 'people', title: 'People and teams', icon: 'users', group: 'Spending', roles: ['admin', 'lead'], render: people },
    { path: 'models', title: 'Models', icon: 'boxes', group: 'Prices and models', roles: ['admin', 'finance'], render: models },
    { path: 'prices', title: 'Prices', icon: 'tag', group: 'Prices and models', roles: ['admin', 'lead', 'finance', 'developer'], render: prices },
    { path: 'proposals', title: 'Price proposals', icon: 'file-pen-line', group: 'Prices and models', roles: ['admin'], render: proposals, count: () => D.proposals.length },
    { path: 'sources', title: 'Price sources', icon: 'rss', group: 'Prices and models', roles: ['admin', 'finance'], render: sources },
    { path: 'unpriced', title: 'Unpriced usage', icon: 'circle-dollar-sign', group: 'Prices and models', roles: ['admin', 'finance'], render: unpriced, count: () => D.unpriced.length },
    { path: 'audit', title: 'Audit log', icon: 'scroll-text', group: 'Oversight', roles: ['admin', 'lead'], render: audit },
    { path: 'tool-reviews', title: 'Tool reviews', icon: 'wrench', group: 'Oversight', roles: ['admin'], render: toolReviews, count: () => D.toolReviews.length },
    { path: 'history', title: 'Change history', icon: 'history', group: 'Oversight', roles: ['admin'], render: changeHistory },
    { path: 'access', title: 'Access', icon: 'key-round', group: 'Administration', roles: ['admin'], render: access },
    { path: 'health', title: 'System health', icon: 'heart-pulse', group: 'Administration', roles: ['admin'], render: health },
    { path: 'my-usage', title: 'My usage', icon: 'user-round', group: 'You', roles: ['admin', 'lead', 'finance', 'developer'], render: myUsage },
  ];
  const homeFor = (r) => (r === 'developer' ? 'my-usage' : 'overview');

  // Overview ---------------------------------------------------------------
  function overview() {
    if (settings.role === 'lead') return overviewLead();
    const admin = settings.role === 'admin';
    const org = D.budgets.find((b) => b.id === 'b-acme-m');
    const refused = D.refusalCounts.reduce((s, r) => s + r.count, 0);
    const over = D.budgets.filter((b) => pct(b) >= 80).sort((a, b) => pct(b) - pct(a));
    const items = [
      { kind: 'critical', word: 'Used up', n: over.filter((b) => pct(b) >= 100).length, text: 'Budget used up: growth, monthly. Its requests are refused until 1 Jan.', href: '#/budgets', act: 'Open budgets' },
      { kind: 'critical', word: 'Failing', n: 1, text: 'Price source failing: GPU cluster price list, last read 19 Dec, 06:00 UTC.', href: '#/sources', act: 'Open sources' },
      { kind: 'warning', word: 'Near limit', n: over.filter((b) => pct(b) < 100).length, text: 'Budgets at 80% or more of their limit.', href: '#/budgets', act: 'Open budgets' },
      { kind: 'warning', word: 'No rate', n: D.unpriced.length, text: 'Routes with unpriced usage. Requests were served and recorded, not charged.', href: '#/unpriced', act: 'Add rates' },
      { kind: 'warning', word: 'Incomplete', n: 3, text: 'Approved models missing a rate for a usage kind they report.', href: '#/models', act: 'Open models' },
      { kind: 'warning', word: 'Lost reports', n: 2, text: 'Usage reports lost in the last 24 hours (gateway counted 2 more requests).', href: '#/health', act: 'Open health', adminOnly: true },
      { kind: 'pending', word: 'Pending approval', n: D.proposals.length, text: 'Price proposals waiting for review, from 2 people and 1 agent.', href: '#/proposals', act: 'Review', adminOnly: true },
      { kind: 'pending', word: 'Pending approval', n: 1, text: 'Model waiting for approval, and 2 models requested but not registered.', href: '#/models', act: 'Open models' },
      { kind: 'pending', word: 'Pending review', n: D.toolReviews.length, text: 'MCP tool definitions waiting for review. Changed tools stay hidden until approved.', href: '#/tool-reviews', act: 'Review', adminOnly: true },
      { kind: 'scheduled', word: 'Scheduled', n: 1, text: 'Price change scheduled: llama-3.3-70b (self-hosted) from 1 Jan 2027, 00:00 UTC.', href: '#/prices', act: 'Open prices' },
    ].filter((i) => admin || !i.adminOnly);
    const teamRows = D.teams.map((t) => ({ name: t.name, value: t.month, cls: `s${D.teamColors[t.name]}` }));
    const modelRows = D.modelSpend.map((m) => ({ name: m.model, sub: routeLabel(m.route), value: m.amount }));
    return `${pageHeader('Overview', 'This month so far, 1 to 20 December 2026. All times are UTC.', `<a class="btn" href="#/spending">${icon('chart-column')}Open spending</a>`)}
      <section class="certificate" aria-label="Spending summary">
        <div><p class="figure-label">Spent today</p><p class="figure">${money(412.38)}</p><p class="figure-note">Since 00:00 UTC, all teams</p></div>
        <div><p class="figure-label">Spent this month</p><p class="figure">${money(org.spent)}</p>
          <div class="meter-row"><span class="figure-note">${Math.round(pct(org))}% of the ${money(org.limit)} acme budget</span><span></span><span class="meter">${meterFluid(pct(org))}</span></div></div>
        <div><p class="figure-label">Requests refused today</p><p class="figure">${refused}</p><p class="figure-note"><a href="#/audit">See refusals by reason</a></p></div>
      </section>
      <div class="grid span-main">
        <section class="panel" aria-labelledby="att-h"><div class="panel-head"><h2 id="att-h">Needs attention</h2><span class="sub">${items.length} items</span></div>
          <ul class="attention">${items.map((i) => `<li>${status(i.kind, i.word)}<span>${esc(i.text)}</span><span class="end-cell"><span class="count" aria-label="${i.n} items">${i.n}</span> <a href="${i.href}">${esc(i.act)}</a></span></li>`).join('')}</ul>
        </section>
        <section class="panel" aria-labelledby="near-h"><div class="panel-head"><h2 id="near-h">Budgets at 80% or more</h2></div>
          ${over.slice(0, 5).map((b) => `<div class="meter-row"><span class="who">${esc(b.owner)} <span class="muted">${esc(b.period.toLowerCase())}</span></span><span class="vals num">${budgetWords(b)}</span><span class="meter">${meterFluid(pct(b))}</span><span class="muted num">${money(b.spent)} of ${money(b.limit)}</span><span class="muted">Resets ${esc(b.resets)}</span></div>`).join('')}
          <p class="section-gap"><a href="#/budgets">All ${D.budgets.length} budgets</a></p>
        </section>
      </div>
      <div class="grid cols-2 section-gap">
        <section class="panel" aria-labelledby="team-h"><div class="panel-head"><h2 id="team-h">Spending by team</h2><span class="sub">This month</span></div>${hbars(teamRows, { cls: (r) => r.cls })}</section>
        <section class="panel" aria-labelledby="model-h"><div class="panel-head"><h2 id="model-h">Spending by model</h2><span class="sub">This month, by provider route</span></div>${hbars(modelRows)}</section>
      </div>`;
  }
  const routeLabel = (r) => ({ anthropic: 'Anthropic', openai: 'OpenAI', openrouter: 'OpenRouter', 'local-gpu': 'Self-hosted' }[r] || r);

  function overviewLead() {
    const team = D.teams.find((t) => t.name === role().team);
    const tb = D.budgets.find((b) => b.id === 'b-ml-m');
    const members = D.users.filter((u) => u.team === team.name && u.month > 0).sort((a, b) => b.month - a.month);
    const memberBudgets = D.budgets.filter((b) => b.team === team.name).sort((a, b) => pct(b) - pct(a));
    return `${pageHeader('Overview', `Team ${esc(team.name)}, 1 to 20 December 2026. All times are UTC.`, readOnlyNote())}
      <section class="certificate" aria-label="Team spending summary">
        <div><p class="figure-label">Team spent this month</p><p class="figure">${money(team.month)}</p><div class="meter-row"><span class="figure-note">${Math.round(pct(tb))}% of the ${money(tb.limit)} team budget</span><span></span><span class="meter">${meterFluid(pct(tb))}</span></div></div>
        <div><p class="figure-label">Members near a limit</p><p class="figure">${memberBudgets.filter((b) => pct(b) >= 80).length}</p><p class="figure-note">At 80% or more of a budget</p></div>
        <div><p class="figure-label">Team requests refused today</p><p class="figure">2</p><p class="figure-note"><a href="#/audit">See why</a></p></div>
      </section>
      <div class="grid cols-2">
        <section class="panel" aria-labelledby="m-h"><div class="panel-head"><h2 id="m-h">Spending by member</h2><span class="sub">This month</span></div>${hbars(members.map((u) => ({ name: u.name, value: u.month })))}</section>
        <section class="panel" aria-labelledby="mb-h"><div class="panel-head"><h2 id="mb-h">Member budgets</h2></div>
          ${memberBudgets.map((b) => `<div class="meter-row"><span class="who">${esc(b.owner)} <span class="muted">${esc(b.period.toLowerCase())}</span></span><span class="vals num">${budgetWords(b)}</span><span class="meter">${meterFluid(pct(b))}</span><span class="muted num">${money(b.spent)} of ${money(b.limit)}</span><span class="muted">Resets ${esc(b.resets)}</span></div>`).join('')}
        </section>
      </div>
      <section class="panel section-gap" aria-labelledby="tm-h"><div class="panel-head"><h2 id="tm-h">Team spending by model</h2><span class="sub">This month</span></div>
        ${hbars([{ name: 'claude-sonnet-4.5', sub: 'Anthropic', value: 1702.11 }, { name: 'gpt-5', sub: 'OpenAI', value: 1044.36 }, { name: 'google/gemini-2.5-pro', sub: 'OpenRouter', value: 611.20 }, { name: 'claude-opus-4.5', sub: 'Anthropic', value: 420.08 }, { name: 'llama-3.3-70b', sub: 'Self-hosted', value: 134.65 }])}</section>`;
  }

  // Spending ---------------------------------------------------------------
  function spendingSeries() {
    const teams = settings.role === 'lead' ? [role().team] : Object.keys(D.daily);
    return teams.map((t) => ({ name: t, cls: `s${D.teamColors[t]}`, values: D.daily[t] }));
  }
  function spending() {
    const series = spendingSeries();
    const total = (s) => s.values.reduce((a, b) => a + b, 0);
    const grand = series.reduce((a, s) => a + total(s), 0);
    const groups = [['team', 'Team'], ['user', 'User'], ['org', 'Organization'], ['model', 'Model'], ['route', 'Route'], ['group', 'Model group']];
    const tableRows = series.map((s) => `<tr><th scope="row"><span class="swatch ${s.cls}" aria-hidden="true"></span> ${esc(s.name)}</th>${s.values.map((v) => `<td class="n">${money(v)}</td>`).join('')}<td class="n"><strong>${money(total(s))}</strong></td></tr>`).join('');
    const content = `
      ${legend(series)}
      ${stackedColumns(series, D.days, { title: 'Daily spending by team, 7 to 20 December' })}
      <details class="table-view"><summary>Show as table</summary><div class="table-wrap"><table class="data"><caption>Daily spending by team, dollars</caption><thead><tr><th scope="col">Team</th>${D.days.map((d) => `<th scope="col" class="n">${esc(d)}</th>`).join('')}<th scope="col" class="n">Total</th></tr></thead><tbody>${tableRows}</tbody></table></div></details>`;
    return `${pageHeader('Spending', settings.role === 'lead' ? `Team ${esc(role().team)} only. Totals match the ledger and the CSV export exactly.` : 'Totals match the ledger and the CSV export exactly. Figures from the last 7 days open to the requests behind them.', `<button class="btn" type="button" data-action="export-csv">${icon('download')}Export CSV</button>`)}
      <div class="filters" role="group" aria-label="Report settings">
        <div class="field"><label for="sp-by">Group by</label><select id="sp-by" class="input">${groups.map(([k, l]) => `<option value="${k}" ${k === ui.spendBy ? 'selected' : ''}>${l}</option>`).join('')}</select></div>
        <div class="field"><label for="sp-range">Time range</label><select id="sp-range" class="input"><option>Last 14 days</option><option>This month</option><option>Last month</option><option>Last 12 months</option><option>Custom range…</option></select></div>
        <div class="field"><span class="label" id="grain-l">Grouped by</span><div class="segmented" role="group" aria-labelledby="grain-l">${['hour', 'day', 'week', 'month'].map((g) => `<button type="button" data-action="grain" data-grain="${g}" aria-pressed="${ui.spendGrain === g}">${g[0].toUpperCase() + g.slice(1)}</button>`).join('')}</div></div>
      </div>
      <p class="muted" id="grain-note">Hourly figures are kept for the last 7 days; daily for 14 months, weekly for 27 months and monthly for 38 months.</p>
      <div class="grid span-main section-gap">
        <section class="panel" aria-labelledby="sp-h"><div class="panel-head"><h2 id="sp-h">Daily spending by team</h2><span class="sub">7 to 20 December</span></div>
          ${listState(content, { what: 'spending', empty: ['No spending in this range', 'No charged requests between these dates. Choose a longer range, or check Unpriced usage for usage that was served but not charged.'] })}
        </section>
        <section class="panel flush" aria-labelledby="spt-h"><div class="panel-head"><h2 id="spt-h">Totals</h2><span class="sub">Last 14 days</span></div>
          <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Team</th><th scope="col" class="n">Spent</th><th scope="col"><span class="visually-hidden">Requests</span></th></tr></thead>
          <tbody>${series.map((s) => `<tr><th scope="row"><span class="swatch ${s.cls}" aria-hidden="true"></span> ${esc(s.name)}</th><td class="n">${money(total(s))}</td><td><a href="#/audit">Requests</a></td></tr>`).join('')}</tbody>
          <tfoot><tr><th scope="row">Total</th><td class="n">${money(grand)}</td><td></td></tr></tfoot></table></div>
        </section>
      </div>`;
  }

  // Budgets ----------------------------------------------------------------
  function visibleBudgets() {
    let list = D.budgets.slice();
    if (settings.role === 'lead') list = list.filter((b) => b.owner === role().team || b.team === role().team);
    return list.sort((a, b) => pct(b) - pct(a));
  }
  function budgets() {
    const list = visibleBudgets();
    const admin = canChange();
    const rows = list.map((b) => `<tr>
        <th scope="row"><span class="cell-stack"><span>${esc(b.owner)}</span><span class="muted">${esc(b.kind)}</span></span></th>
        <td>${esc(b.period)}</td>
        <td class="n">${money(b.limit)}</td><td class="n">${money(b.spent)}</td><td class="n">${money(Math.max(b.limit - b.spent, 0))}</td>
        <td><span class="meter-cell"><span>${meterFluid(pct(b))}</span><span class="num">${budgetWords(b)}</span></span></td>
        <td>${esc(b.resets)}</td>
        ${admin ? `<td><button class="btn sm" type="button" data-action="edit-budget" data-id="${b.id}" aria-label="Change budget ${esc(b.owner)} ${esc(b.period.toLowerCase())}">${icon('pencil')}Change</button></td>` : ''}
      </tr>`).join('');
    const table = `<div class="table-wrap"><table class="data"><caption class="visually-hidden">Budgets sorted by percentage used, highest first</caption><thead><tr>
        <th scope="col">Owner</th><th scope="col">Period</th><th scope="col" class="n">Limit</th><th scope="col" class="n">Spent</th><th scope="col" class="n">Remaining</th>
        <th scope="col" aria-sort="descending"><button class="sort-btn" type="button">Used ${icon('chevron-right', 'icon sm')}</button></th><th scope="col">Resets</th>${admin ? '<th scope="col"><span class="visually-hidden">Actions</span></th>' : ''}</tr></thead><tbody>${rows}</tbody></table></div>`;
    const actions = admin
      ? `<button class="btn" type="button" data-action="toast" data-msg="Budgets exported as budgets-2026-12-20.json">${icon('download')}Export</button><button class="btn" type="button" data-action="toast" data-msg="Choose a budgets file to import. You will see the changes before they apply.">${icon('upload')}Import</button><button class="btn primary" type="button" data-action="edit-budget" data-id="new">${icon('plus')}New budget</button>`
      : readOnlyNote();
    return `${pageHeader('Budgets', 'Every budget, sorted by how close it is to its limit. Warnings start at 80%. Enforcement is approximate: requests already in flight can take a budget slightly over.', actions)}
      <div class="filters" role="group" aria-label="Filter budgets">
        <div class="field grow"><label for="b-q">Owner</label><input id="b-q" class="input" type="search" placeholder="Team, user or organization"></div>
        <div class="field"><label for="b-kind">Owner kind</label><select id="b-kind" class="input"><option>All</option><option>User</option><option>Team</option><option>Organization</option></select></div>
        <div class="field"><label for="b-period">Period</label><select id="b-period" class="input"><option>All</option><option>Daily</option><option>Weekly</option><option>Monthly</option></select></div>
        <div class="field"><label for="b-used">Used</label><select id="b-used" class="input"><option>Any</option><option>80% or more</option><option>Used up</option></select></div>
      </div>
      <section class="panel flush" aria-label="Budgets">${listState(table, { what: 'budgets', empty: ['No budgets yet', 'Without a budget, spending is recorded but never limited. Create one for a team, a user or the whole organization.'], emptyAction: admin ? '<button class="btn primary" type="button" data-action="edit-budget" data-id="new">New budget</button>' : '' })}
        <div class="pager"><span>${list.length} budgets</span><span>Times are UTC</span></div></section>
      ${settings.role === 'lead' ? '' : `<section class="panel flush section-gap" aria-labelledby="def-h"><div class="panel-head"><h2 id="def-h">Defaults for new owners</h2><span class="sub">Applied the first time a user or team is seen</span></div>
        <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Applies to</th><th scope="col">Period</th><th scope="col" class="n">Limit</th>${admin ? '<th scope="col"><span class="visually-hidden">Actions</span></th>' : ''}</tr></thead><tbody>
        ${D.budgetDefaults.map((d) => `<tr><th scope="row">${esc(d.kind)}</th><td>${esc(d.period)}</td><td class="n">${money(d.limit)}</td>${admin ? `<td><button class="btn sm" type="button" data-action="toast" data-msg="Default editing opens the same drawer as a budget.">${icon('pencil')}Change</button></td>` : ''}</tr>`).join('')}</tbody></table></div></section>`}`;
  }

  function budgetDrawer(id) {
    const isNew = id === 'new';
    const b = isNew ? { owner: '', kind: 'Team', period: 'Monthly', limit: 0, spent: 0, resets: '1 Jan 2027', version: 0 } : D.budgets.find((x) => x.id === id);
    const p = isNew ? 0 : pct(b);
    const body = `
      ${isNew ? `<div class="form-grid"><div class="field"><label for="nb-owner">Owner</label><input id="nb-owner" class="input" placeholder="Team, user or organization"></div><div class="field"><label for="nb-kind">Owner kind</label><select id="nb-kind" class="input"><option>Team</option><option>User</option><option>Organization</option></select></div><div class="field"><label for="nb-period">Period</label><select id="nb-period" class="input"><option>Monthly</option><option>Weekly</option><option>Daily</option></select></div></div>`
        : `<dl class="facts"><dt>Owner</dt><dd>${esc(b.owner)} (${esc(b.kind.toLowerCase())})</dd><dt>Period</dt><dd>${esc(b.period)}, resets ${esc(b.resets)}</dd><dt>Spent</dt><dd class="num">${money(b.spent)}</dd></dl>`}
      <div class="field section-gap"><label for="limit">Limit in US dollars</label><input id="limit" class="input money" inputmode="decimal" value="${b.limit ? b.limit.toFixed(2) : ''}" aria-describedby="limit-hint limit-err"><span class="hint" id="limit-hint">Zero blocks all requests for this owner. Warnings at 80% and 100%.</span><span class="error-text" id="limit-err" hidden>${glyph('critical')}Enter an amount, for example 60.00</span></div>
      ${isNew ? '' : `<div class="section-gap"><p class="label"><strong>Before and after</strong></p>
        <div class="meter-row"><span>Now</span><span class="num" id="pv-now">${budgetWords(b)}</span><span class="meter">${meterFluid(p)}</span></div>
        <div class="meter-row"><span>With the new limit</span><span class="num" id="pv-after">${budgetWords(b)}</span><span class="meter" id="pv-meter">${meterFluid(p)}</span></div></div>
        <p class="muted section-gap">You are editing version ${b.version}. If someone else saves first, this change is refused and their values are shown so you can try again.</p>`}`;
    const foot = `${isNew ? '' : `<button class="btn danger" type="button" data-action="confirm-remove" data-id="${b.id}">Remove budget</button>`}<span class="spacer"></span><button class="btn" type="button" data-action="close-overlay">Cancel</button><button class="btn primary" type="button" data-action="save-budget" data-id="${isNew ? 'new' : b.id}">Save budget</button>`;
    openDrawer(isNew ? 'New budget' : `Change budget: ${b.owner}`, isNew ? 'Set a spending limit for a team, user or organization.' : `${b.period} budget. The table stays in view behind this panel.`, body, foot);
    const input = $('#limit');
    if (!isNew) {
      input.addEventListener('input', () => {
        const v = parseFloat(input.value);
        if (!(v > 0)) return;
        const np = (b.spent / v) * 100;
        $('#pv-after').innerHTML = `${Math.round(np)}%${budgetState(np).kind ? ` ${status(budgetState(np).kind, budgetState(np).word)}` : ''}`;
        $('#pv-meter').innerHTML = meterFluid(np);
      });
    }
  }

  // People and teams ------------------------------------------------------
  function people() {
    const lead = settings.role === 'lead';
    const admin = canChange();
    const teams = lead ? D.teams.filter((t) => t.name === role().team) : D.teams;
    const users = lead ? D.users.filter((u) => u.team === role().team) : D.users;
    const teamBudget = (t) => D.budgets.find((b) => b.owner === t.name && b.period === 'Monthly');
    const teamTable = `<div class="table-wrap"><table class="data"><thead><tr><th scope="col">Team</th><th scope="col">Organization</th><th scope="col" class="n">Members</th><th scope="col" class="n">This month</th><th scope="col">Monthly budget</th><th scope="col">Status</th></tr></thead><tbody>
      ${teams.map((t) => { const b = teamBudget(t); return `<tr><th scope="row"><a href="#/people/team/${esc(t.name)}">${esc(t.name)}</a></th><td>${esc(t.org)}</td><td class="n">${t.members}</td><td class="n">${money(t.month)}</td><td>${b ? `<span class="meter-cell"><span>${meterFluid(pct(b))}</span><span class="num">${budgetWords(b)}</span></span>` : '<span class="muted">No budget</span>'}</td><td>${status('good', 'Active')}</td></tr>`; }).join('')}</tbody></table></div>`;
    const userTable = `<div class="table-wrap"><table class="data"><thead><tr><th scope="col">User</th><th scope="col">Team</th><th scope="col">Roles</th><th scope="col" class="n">This month</th><th scope="col">Last request</th><th scope="col">Status</th>${admin ? '<th scope="col"><span class="visually-hidden">Actions</span></th>' : ''}</tr></thead><tbody>
      ${users.map((u) => `<tr><th scope="row">${esc(u.name)}</th><td>${esc(u.team || '—')}</td><td>${u.roles.map((r) => `<span class="tag">${esc(r)}</span>`).join(' ')}</td><td class="n">${money(u.month)}</td><td class="num">${esc(u.last)}</td>
        <td>${u.blocked ? `<span class="cell-stack">${status('critical', 'Blocked')}<span class="muted">${esc(u.blocked.reason)}</span></span>` : status('good', 'Active')}</td>
        ${admin ? `<td>${u.blocked ? `<button class="btn sm" type="button" data-action="confirm-block" data-who="${esc(u.name)}" data-unblock="1">Unblock</button>` : `<button class="btn sm danger" type="button" data-action="confirm-block" data-who="${esc(u.name)}">${icon('ban')}Block</button>`}</td>` : ''}</tr>`).join('')}</tbody></table></div>`;
    return `${pageHeader('People and teams', lead ? `Your team, ${esc(role().team)}. Team leads see their own teams only.` : 'Users and teams come from sign-in claims. Blocking takes effect on the next request, on every instance within about a second.', readOnlyNote())}
      <div class="segmented" role="group" aria-label="Show">
        <button type="button" data-action="people-tab" data-tab="teams" aria-pressed="${ui.peopleTab === 'teams'}">Teams</button>
        <button type="button" data-action="people-tab" data-tab="users" aria-pressed="${ui.peopleTab === 'users'}">Users</button>
      </div>
      <section class="panel flush section-gap" aria-label="${ui.peopleTab === 'teams' ? 'Teams' : 'Users'}">${listState(ui.peopleTab === 'teams' ? teamTable : userTable, { what: ui.peopleTab, empty: ['Nobody has signed in yet', 'Users and teams appear here after their first request or sign-in. Check the role mappings on the Access screen if people expect to be here.'] })}</section>`;
  }

  function teamDetail(name) {
    if (settings.role === 'lead' && name !== role().team) {
      return refusalPage(`You can't view team ${name}`, `Team leads see only their own teams. You lead ${role().team}. If you need to see ${name}, ask a platform admin to add it to your role mapping.`);
    }
    const t = D.teams.find((x) => x.name === name);
    if (!t) return notFound();
    const members = D.users.filter((u) => u.team === name);
    const bs = D.budgets.filter((b) => b.owner === name || b.team === name).sort((a, b) => pct(b) - pct(a));
    const reqs = D.audit.filter((a) => a.team === name);
    const admin = canChange();
    return `${pageHeader(name, `Team in organization ${esc(t.org)}, ${t.members} members. Lead: ${esc(t.lead)}.`, admin ? `<button class="btn danger" type="button" data-action="confirm-block" data-who="team ${esc(name)}">${icon('ban')}Block team</button>` : readOnlyNote(), crumbs([['#/people', 'People and teams'], ['', name]]))}
      <div class="grid cols-2">
        <section class="panel" aria-labelledby="tb-h"><div class="panel-head"><h2 id="tb-h">Budgets</h2></div>
          ${bs.map((b) => `<div class="meter-row"><span class="who">${esc(b.owner)} <span class="muted">${esc(b.period.toLowerCase())}</span></span><span class="vals num">${budgetWords(b)}</span><span class="meter">${meterFluid(pct(b))}</span><span class="muted num">${money(b.spent)} of ${money(b.limit)}</span><span class="muted">Resets ${esc(b.resets)}</span></div>`).join('') || '<p class="muted">No budgets for this team.</p>'}</section>
        <section class="panel" aria-labelledby="ts-h"><div class="panel-head"><h2 id="ts-h">Spending by member</h2><span class="sub">This month</span></div>${hbars(members.filter((m) => m.month > 0).map((m) => ({ name: m.name, value: m.month })))}</section>
      </div>
      <section class="panel flush section-gap" aria-labelledby="tr-h"><div class="panel-head"><h2 id="tr-h">Recent requests</h2><span class="sub">Including refusals, with the message the caller saw</span></div>${auditTable(reqs)}</section>`;
  }

  // Models -----------------------------------------------------------------
  function completeness(m) {
    const missing = [];
    m.routes.forEach((id) => { const r = routeById(id); r.expects.forEach((k) => { if (r.rates[k] === undefined) missing.push(`${kindLabel(k)} (${r.provider})`); }); });
    return missing;
  }
  function models() {
    const admin = canChange();
    const statusOf = (s) => (s === 'approved' ? status('good', 'Approved') : s === 'pending' ? status('pending', 'Pending approval') : status('neutral', 'Disabled'));
    const rows = D.models.map((m) => {
      const miss = completeness(m);
      return `<tr><th scope="row">${esc(m.name)}${m.note ? `<span class="cell-stack"><span class="muted">${esc(m.note)}</span></span>` : ''}</th><td>${esc(m.group)}</td><td>${statusOf(m.status)}</td>
        <td>${m.routes.length ? `<span class="cell-stack">${m.routes.map((id) => { const r = routeById(id); return `<a href="#/prices/route/${r.id}">${esc(r.provider)}</a>`; }).join('')}</span>` : '<span class="muted">No routes</span>'}</td>
        <td>${m.status !== 'approved' ? '<span class="muted">—</span>' : miss.length ? `<span class="cell-stack">${status('warning', 'No rate')}<span class="muted">${esc(miss.join(', '))}</span></span>` : status('good', 'Complete')}</td>
        ${admin ? `<td>${m.status === 'pending' ? `<button class="btn sm primary" type="button" data-action="approve-model" data-name="${esc(m.name)}">Approve model</button>` : `<button class="btn sm" type="button" data-action="toast" data-msg="Group and status editing opens a drawer like budgets.">${icon('pencil')}Change</button>`}</td>` : ''}</tr>`;
    }).join('');
    return `${pageHeader('Models', 'A model must be approved before it is served. A missing price never refuses a request; it is listed here as a warning.', admin ? `<button class="btn primary" type="button" data-action="toast" data-msg="Adding a model opens a form for its name, group and routes.">${icon('plus')}Add model</button>` : readOnlyNote())}
      <div class="callout callout--warning">${status('warning', 'Incomplete')}<p>3 approved models report a usage kind that has no rate. Their requests are served, and that usage is recorded as unpriced until a rate is added. <a href="#/unpriced">Open unpriced usage</a></p></div>
      <section class="panel flush section-gap" aria-labelledby="reg-h"><div class="panel-head"><h2 id="reg-h">Registry</h2><span class="sub">${D.models.length} models</span></div>
        ${listState(`<div class="table-wrap"><table class="data"><thead><tr><th scope="col">Model</th><th scope="col">Group</th><th scope="col">Status</th><th scope="col">Provider routes</th><th scope="col">Rates</th>${admin ? '<th scope="col"><span class="visually-hidden">Actions</span></th>' : ''}</tr></thead><tbody>${rows}</tbody></table></div>`, { what: 'models', empty: ['No models registered', 'Approve the models your gateway serves. On upgrade, models seen in the last 30 days are proposed here for approval.'] })}</section>
      <div class="grid cols-2 section-gap">
        <section class="panel flush" aria-labelledby="unreg-h"><div class="panel-head"><h2 id="unreg-h">Requested but not registered</h2><span class="sub">Refused at the gateway check</span></div>
          <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Model name</th><th scope="col" class="n">Requests</th><th scope="col">Last asked</th>${admin ? '<th scope="col"><span class="visually-hidden">Actions</span></th>' : ''}</tr></thead><tbody>
          ${D.unregistered.map((u) => `<tr><th scope="row">${esc(u.name)}</th><td class="n">${u.requests}</td><td>${esc(u.last)}</td>${admin ? `<td><button class="btn sm" type="button" data-action="approve-model" data-name="${esc(u.name)}">Register and approve</button></td>` : ''}</tr>`).join('')}</tbody></table></div></section>
        <section class="panel flush" aria-labelledby="grp-h"><div class="panel-head"><h2 id="grp-h">Model groups</h2><span class="sub">Which servers serve which models</span></div>
          <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Group</th><th scope="col">Servers</th><th scope="col" class="n">Models</th></tr></thead><tbody>
          ${D.groups.map((g) => `<tr><th scope="row">${esc(g.name)}</th><td>${esc(g.servers)}</td><td class="n">${g.models}</td></tr>`).join('')}</tbody></table></div></section>
      </div>`;
  }

  // Prices -----------------------------------------------------------------
  const MAIN_KINDS = ['input', 'output', 'cache_read', 'cache_write'];
  function rateCell(r, k) {
    const v = r.rates[k];
    const expected = r.expects.includes(k);
    let next = '';
    if (r.scheduled && r.scheduled.rates[k] !== undefined && !ui.priceDate) {
      next = `<span class="rate-next">${glyph('scheduled')}<span>${rate(r.scheduled.rates[k])} from 1 Jan</span></span>`;
    }
    if (v === undefined) return `<td class="n">${expected ? `<span class="rate-missing">${status('warning', 'No rate')}</span>` : '<span class="muted" aria-label="Not used">—</span>'}</td>`;
    let shown = v;
    if (ui.priceDate && r.id === 'local--llama-3.3-70b' && ui.priceDate < '2026-12-02') shown = ui.priceDate < '2026-10-04' ? 0.3 : 0.25;
    return `<td class="n"><span class="cell-stack"><span>${rate(shown)}</span>${next}</span></td>`;
  }
  // The second line under a source tag says where the price came from,
  // without repeating the tag's own word.
  function sourceLine(src) {
    if (src.kind === 'trusted') return src.label;
    if (src.kind === 'reviewed') return `Pricing page, approved by ${src.approvedBy}`;
    return `By ${src.by}, approved by ${src.approvedBy}`;
  }
  function prices() {
    const admin = canChange();
    const dev = settings.role === 'developer';
    const list = dev ? D.routes.filter((r) => D.myUsage.models.includes(r.model)) : D.routes;
    const otherRates = (r) => {
      const extra = Object.keys(r.rates).filter((k) => !MAIN_KINDS.includes(k)).map((k) => `${kindLabel(k)} ${rate(r.rates[k])}${kindUnit(k).startsWith('per 1M') ? '' : ` ${kindUnit(k)}`}`);
      const missing = r.expects.filter((k) => !MAIN_KINDS.includes(k) && r.rates[k] === undefined).map((k) => kindLabel(k));
      return `${extra.length ? `<span class="cell-stack">${extra.map((e) => `<span>${esc(e)}</span>`).join('')}</span>` : ''}${missing.length ? status('warning', `No rate: ${missing.join(', ')}`) : ''}${!extra.length && !missing.length ? '<span class="muted">—</span>' : ''}${r.tiers ? `<span class="cell-stack"><span class="muted">${r.tiers.length} tier: ${esc(r.tiers[0].when.toLowerCase())}</span></span>` : ''}`;
    };
    const rows = list.map((r) => `<tr>
        <th scope="row"><span class="cell-stack"><a href="#/prices/route/${r.id}">${esc(r.model)}</a><span class="muted">${esc(r.provider)}, as ${esc(r.upstream)}</span></span></th>
        ${MAIN_KINDS.map((k) => rateCell(r, k)).join('')}
        <td>${otherRates(r)}</td>
        <td><span class="cell-stack">${sourceTag(r.source)}<span class="muted">${esc(sourceLine(r.source))}</span></span></td>
        <td>${esc(r.source.since)}</td></tr>`).join('');
    const dateField = `<div class="field"><label for="price-date">Prices on</label><input id="price-date" class="input" type="date" value="${esc(ui.priceDate)}" max="2026-12-20" aria-describedby="price-date-hint"><span class="hint" id="price-date-hint">Leave empty for prices in effect now</span></div>`;
    const banner = ui.priceDate
      ? `<div class="callout callout--pending">${status('pending', 'Past date')}<p>Showing prices that were in effect on ${esc(new Date(`${ui.priceDate}T00:00:00Z`).toLocaleDateString('en-GB', { day: 'numeric', month: 'long', year: 'numeric', timeZone: 'UTC' }))}, 00:00 UTC. Charges made then used these prices and are never recalculated. <button class="btn sm ghost" type="button" data-action="price-now">Show prices now</button></p></div>`
      : `<div class="grid cols-2">
          <div class="callout callout--scheduled">${status('scheduled', 'Scheduled')}<p><strong>llama-3.3-70b, self-hosted:</strong> input and output go from $0.20 to $0.15 on 1 Jan 2027 at 00:00 UTC. Approved by erin. <a href="#/prices/route/local--llama-3.3-70b">See the route's timeline</a></p></div>
          <div class="callout callout--warning">${status('warning', 'No rate')}<p>3 routes have a usage kind without a rate. Requests are still served; that usage is recorded as unpriced. <a href="#/unpriced">Open unpriced usage</a></p></div>
        </div>`;
    return `${pageHeader('Prices', 'Per provider route, in US dollars per million tokens unless a rate says otherwise. A change applies on every instance within about a second, with no restart or deploy.', `${admin ? `<a class="btn" href="#/sources">${icon('rss')}Price sources</a><button class="btn primary" type="button" data-action="propose" data-route="">${icon('plus')}Propose a price</button>` : readOnlyNote()}`)}
      <div class="filters">${dateField}<div class="field grow"><label for="pr-q">Model or route</label><input id="pr-q" class="input" type="search" placeholder="For example gemini or OpenRouter"></div>
        <div class="field"><label for="pr-src">Source</label><select id="pr-src" class="input"><option>All sources</option><option>Trusted list</option><option>Reviewed</option><option>Set by a person</option></select></div></div>
      ${banner}
      <section class="panel flush section-gap" aria-labelledby="pt-h"><div class="panel-head"><h2 id="pt-h">${ui.priceDate ? 'Prices on the chosen date' : 'Prices in effect now'}</h2><span class="sub">${list.length} routes. The same model from two providers has two prices.</span></div>
        ${listState(`<div class="table-wrap"><table class="data prices"><thead><tr><th scope="col">Model and route</th>${MAIN_KINDS.map((k) => `<th scope="col" class="n">${kindLabel(k)}</th>`).join('')}<th scope="col">Other rates and tiers</th><th scope="col">Source</th><th scope="col">Since</th></tr></thead><tbody>${rows}</tbody></table></div>`, { what: 'prices', empty: ['No prices yet', 'Requests are served and their usage is recorded as unpriced until a price exists. Import the gateway\'s built-in price list as proposals to start, or propose prices one route at a time.'], emptyAction: admin ? '<button class="btn primary" type="button" data-action="toast" data-msg="The built-in list was imported as 14 proposals for review.">Import built-in prices as proposals</button>' : '' })}</section>`;
  }

  function routeDetail(id) {
    const r = routeById(id);
    if (!r) return notFound();
    const admin = canChange();
    const hist = D.priceHistory[id] || D.priceHistory.default;
    const allKinds = D.rateKinds.filter((k) => r.rates[k.key] !== undefined || r.expects.includes(k.key));
    const src = r.source;
    return `${pageHeader(r.model, `${esc(r.provider)} route, model name at the provider: ${esc(r.upstream)}. Group ${esc(r.group)}.`, admin ? `<button class="btn primary" type="button" data-action="propose" data-route="${r.id}">${icon('file-pen-line')}Propose a change</button>` : readOnlyNote(), crumbs([['#/prices', 'Prices'], ['', `${r.model} (${r.provider})`]]))}
      ${r.scheduled ? `<div class="callout callout--scheduled">${status('scheduled', 'Scheduled')}<p>New rates start on ${esc(r.scheduled.from)}: ${Object.entries(r.scheduled.rates).map(([k, v]) => `${esc(kindLabel(k).toLowerCase())} ${rate(v)}`).join(', ')}. Proposal ${esc(r.scheduled.proposal)} by ${esc(r.scheduled.by)}, approved by ${esc(r.scheduled.approvedBy)}. Requests allowed before then are charged at today's rates.</p></div>` : ''}
      <div class="grid span-main ${r.scheduled ? 'section-gap' : ''}">
        <section class="panel flush" aria-labelledby="rates-h"><div class="panel-head"><h2 id="rates-h">Rates</h2><span class="sub">Price version in effect now</span></div>
          <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Usage kind</th><th scope="col">Unit</th><th scope="col" class="n">Rate</th>${r.scheduled ? '<th scope="col" class="n">From 1 Jan 2027</th>' : ''}</tr></thead><tbody>
          ${allKinds.map((k) => `<tr><th scope="row">${esc(k.label)}</th><td class="muted">${esc(k.unit)}</td><td class="n">${r.rates[k.key] !== undefined ? rate(r.rates[k.key]) : status('warning', 'No rate')}</td>${r.scheduled ? `<td class="n">${r.scheduled.rates[k.key] !== undefined ? `<span class="rate-next">${glyph('scheduled')}<span>${rate(r.scheduled.rates[k.key])}</span></span>` : '<span class="muted">Unchanged</span>'}</td>` : ''}</tr>`).join('')}
          ${(r.tiers || []).map((t) => `<tr class="sub-row"><th scope="row" colspan="${r.scheduled ? 4 : 3}">Tier: ${esc(t.when)}: ${Object.entries(t.rates).map(([k, v]) => `${esc(kindLabel(k).toLowerCase())} ${rate(v)}`).join(', ')}</th></tr>`).join('')}
          </tbody></table></div>
        </section>
        <section class="panel" aria-labelledby="prov-h"><div class="panel-head"><h2 id="prov-h">Source</h2>${sourceTag(src)}</div>
          <dl class="facts"><dt>Set by</dt><dd>${esc(src.by)}</dd><dt>Approved by</dt><dd>${src.approvedBy ? esc(src.approvedBy) : 'Not needed: trusted list for this provider\'s routes'}</dd>
          <dt>Source</dt><dd>${esc(src.label)}</dd>${src.url ? `<dt>Address</dt><dd class="mono-id">${esc(src.url)}</dd>` : ''}${src.read ? `<dt>Read at</dt><dd>${esc(src.read)}</dd>` : ''}
          <dt>Evidence</dt><dd class="mono-id">${esc(src.fingerprint)}</dd><dt>In effect since</dt><dd>${esc(src.since)}</dd></dl></section>
      </div>
      <section class="panel section-gap" aria-labelledby="hist-h"><div class="panel-head"><h2 id="hist-h">Timeline</h2><span class="sub">Every price version for this route. Versions are never changed or deleted.</span></div>
        <ol class="timeline">${hist.map((h) => `<li class="is-${h.state}"><p class="when">${esc(h.when)} ${h.state === 'scheduled' ? status('scheduled', 'Scheduled') : h.state === 'current' ? status('good', 'In effect') : ''}</p><p>${esc(h.text)}</p><p class="what">${esc(h.who)}</p></li>`).join('')}</ol></section>`;
  }

  function proposeDrawer(routeId, kind) {
    const r = routeId ? routeById(routeId) : null;
    const kinds = D.rateKinds.map((k) => `<option value="${k.key}" ${k.key === kind ? 'selected' : ''}>${esc(k.label)} (${esc(k.unit)})</option>`).join('');
    const body = `<div class="field"><label for="pp-route">Provider route</label><select id="pp-route" class="input">${D.routes.map((x) => `<option value="${x.id}" ${r && x.id === r.id ? 'selected' : ''}>${esc(x.model)}: ${esc(x.provider)}</option>`).join('')}</select></div>
      <div class="form-grid section-gap"><div class="field"><label for="pp-kind">Usage kind</label><select id="pp-kind" class="input">${kinds}</select></div>
      <div class="field"><label for="pp-rate">New rate in US dollars</label><input id="pp-rate" class="input money" inputmode="decimal" placeholder="0.60"><span class="hint">Zero means free and is valid</span></div></div>
      <div class="field section-gap"><label for="pp-src">Source</label><select id="pp-src" class="input"><option>Provider pricing page</option><option>Self-hosted cost estimate</option><option>Correction to a trusted list</option></select></div>
      <div class="field section-gap"><label for="pp-url">Source address</label><input id="pp-url" class="input" type="url" placeholder="https://"></div>
      <div class="field section-gap"><label for="pp-ev">Evidence</label><textarea id="pp-ev" class="input" placeholder="Quote the line from the price list, or explain the estimate"></textarea><span class="hint">Stored as text with a fingerprint. Never run or rendered.</span></div>
      <fieldset class="field fieldset section-gap"><legend class="label"><strong>Start</strong></legend><label class="checkbox"><input type="radio" name="pp-when" checked> When approved</label><label class="checkbox"><input type="radio" name="pp-when"> At a date and time (UTC)</label></fieldset>
      <p class="muted section-gap">Proposals wait for a platform admin or an agent with Approve prices. Nobody approves their own proposal.</p>`;
    openDrawer('Propose a price', 'The new rate is not in effect until someone else approves it.', body, '<button class="btn" type="button" data-action="close-overlay">Cancel</button><button class="btn primary" type="button" data-action="submit-proposal">Submit proposal</button>');
  }

  // Price proposals --------------------------------------------------------
  function proposals() {
    const me = role().user;
    const cards = D.proposals.map((p) => {
      const r = routeById(p.route);
      const own = p.by === me;
      const rows = p.changes.map((c) => {
        const delta = c.from === null ? 'New rate' : `${c.to < c.from ? 'Down' : 'Up'} ${Math.abs(((c.to - c.from) / c.from) * 100).toFixed(0)}%`;
        return `<tr><th scope="row"><span class="cell-stack"><span>${esc(kindLabel(c.kind))}</span><span class="muted">${esc(kindUnit(c.kind))}${c.note ? `. ${esc(c.note)}` : ''}</span></span></th><td class="n">${c.from === null ? status('warning', 'No rate') : rate(c.from)}</td><td class="n"><strong>${rate(c.to)}</strong></td><td class="n">${esc(delta)}</td></tr>`;
      }).join('');
      const scheduled = p.effective !== 'When approved';
      return `<article class="proposal" aria-labelledby="${p.id}-h">
        <header class="proposal-head">
          <label class="checkbox"><input type="checkbox" data-action="select-proposal" data-id="${p.id}" ${ui.selected.has(p.id) ? 'checked' : ''} ${own ? 'disabled' : ''} aria-label="Select ${p.id} for bulk approval"></label>
          <div><h2 id="${p.id}-h">${esc(p.id)}: ${esc(r.model)}, ${esc(r.provider)}</h2><p class="meta">${actorIcon(p.byKind).replace('class="icon"', 'class="icon sm"')} Proposed by ${esc(p.by)}${p.byKind === 'agent' ? ' (agent)' : ''} through ${esc(p.via)}, ${esc(p.submitted)}</p></div>
          <span class="push">${status('pending', 'Pending approval')}</span>
        </header>
        <div class="proposal-body">
          <div><table class="data"><caption class="visually-hidden">Rate by rate change</caption><thead><tr><th scope="col">Usage kind</th><th scope="col" class="n">Now</th><th scope="col" class="n">Proposed</th><th scope="col" class="n">Change</th></tr></thead><tbody>${rows}</tbody></table>
            <p class="section-gap">${scheduled ? status('scheduled', `Starts ${p.effective}`) : '<span class="muted">Starts when approved, unless you schedule it.</span>'}</p></div>
          <div><dl class="facts"><dt>Source</dt><dd>${esc(p.source)}</dd>${p.url ? `<dt>Address</dt><dd class="mono-id">${esc(p.url)}</dd><dt>Read at</dt><dd>${esc(p.read)}</dd>` : ''}<dt>Fingerprint</dt><dd class="mono-id">${esc(p.fingerprint)}</dd></dl>
            <p class="untrusted section-gap">${icon('info', 'icon sm')} Evidence as submitted, shown as plain text</p><pre class="def">${esc(p.evidence)}</pre></div>
        </div>
        <footer class="proposal-foot">
          <span class="why">${own ? `${glyph('neutral').replace('<svg', '<svg width="16" height="16"')} You proposed this, so someone else must approve it.` : 'Approving applies the new rates on every instance within about a second.'}</span>
          ${canChange() ? `<button class="btn danger" type="button" data-action="reject" data-id="${p.id}" ${own ? 'disabled' : ''}>Reject</button><button class="btn" type="button" data-action="schedule" data-id="${p.id}" ${own ? 'disabled' : ''}>${icon('calendar-clock')}Approve for a later time</button><button class="btn primary" type="button" data-action="approve" data-id="${p.id}" ${own ? 'disabled' : ''}>${icon('check')}${scheduled ? 'Approve as scheduled' : 'Approve now'}</button>` : ''}
        </footer></article>`;
    }).join('');
    const n = ui.selected.size;
    return `${pageHeader('Price proposals', 'Prices from pricing pages, self-hosted estimates and corrections wait here for approval. Trusted lists apply to their own routes without waiting.', `<button class="btn primary" type="button" data-action="bulk-approve" ${n ? '' : 'disabled'} id="bulk-btn">${icon('check')}Approve selected${n ? ` (${n})` : ''}</button>`)}
      ${listState(cards, { what: 'proposals', empty: ['No proposals waiting', 'New proposals from people, agents and imports appear here. Trusted price lists apply automatically and show on Price sources.'] })}`;
  }

  // Price sources ----------------------------------------------------------
  function sources() {
    const admin = canChange();
    return `${pageHeader('Price sources', 'A provider\'s own price list is trusted for that provider\'s routes only and applies without approval. OpenRouter\'s list never sets the price of the same model from another vendor.', admin ? `<button class="btn" type="button" data-action="toast" data-msg="Adding a source needs its address, the routes it covers and how often to read it.">${icon('plus')}Add source</button>` : readOnlyNote())}
      ${listState(D.sources.map((s) => `<section class="panel ${s !== D.sources[0] ? 'section-gap' : ''}" aria-labelledby="${esc(s.name)}-h">
        <div class="panel-head"><h2 id="${esc(s.name)}-h">${esc(s.name)}</h2>${s.state === 'good' ? status('good', 'Healthy') : status('critical', 'Failing')}<span class="end">${admin ? `<button class="btn sm" type="button" data-action="toast" data-msg="Reading ${esc(s.name)} now. Changes appear here within a minute.">Read now</button>` : ''}</span></div>
        ${s.error ? `<div class="callout callout--critical">${status('critical', 'Failing')}<p>${esc(s.error)} Its routes keep their last prices. Last read successfully ${esc(s.lastOk)}.</p></div>` : ''}
        <dl class="facts section-gap"><dt>Address</dt><dd class="mono-id">${esc(s.url)}</dd><dt>Trusted for</dt><dd>${esc(s.covers)} (${s.routes} routes)</dd><dt>Reads</dt><dd>${esc(s.every)}; last ${esc(s.last)}, next ${esc(s.next)}</dd><dt>Last success</dt><dd>${esc(s.lastOk)}</dd></dl>
        ${s.changes.length ? `<h3 class="section-gap"><strong>Changes applied in the last run</strong></h3><div class="table-wrap"><table class="data"><thead><tr><th scope="col">Route</th><th scope="col">Usage kind</th><th scope="col" class="n">Before</th><th scope="col" class="n">After</th><th scope="col">Applied</th></tr></thead><tbody>${s.changes.map((c) => `<tr><th scope="row">${esc(c.route)}</th><td>${esc(c.kind)}</td><td class="n">${rate(c.from)}</td><td class="n">${rate(c.to)}</td><td>${status('good', 'Applied')} <span class="muted">${esc(c.at)}</span></td></tr>`).join('')}</tbody></table></div>` : ''}
        ${s.dropped.length ? s.dropped.map((d) => `<div class="callout callout--warning section-gap">${status('warning', 'Dropped')}<p>${esc(d.route)} is no longer in the list (since ${esc(d.since)}). It keeps its last price: ${esc(d.keeps)}.</p></div>`).join('') : ''}
      </section>`).join(''), { what: 'price sources', empty: ['No trusted price lists', 'Without a trusted list, every price goes through review. Add a provider\'s published list to keep its routes current automatically.'] })}`;
  }

  // Unpriced usage ---------------------------------------------------------
  function unpriced() {
    const admin = canChange();
    const rows = D.unpriced.map((u) => {
      const r = routeById(u.route);
      return `<tr><th scope="row"><span class="cell-stack"><a href="#/prices/route/${r.id}">${esc(r.model)}</a><span class="muted">${esc(r.provider)}</span></span></th>
        <td>${status('warning', 'No rate')} <span>${esc(kindLabel(u.kind))}</span></td><td class="n">${count(u.qty)} ${esc(u.unit)}</td><td class="n">${count(u.requests)}</td><td>${esc(u.since)}</td>
        <td>${sparkline(u.trend, `Events per day for the last 7 days: ${u.trend.join(', ')}`)}</td>
        <td>${u.proposal ? `<a href="#/proposals">Proposal ${esc(u.proposal)} waiting</a>` : admin ? `<button class="btn sm primary" type="button" data-action="propose" data-route="${r.id}" data-kind="${u.kind}">Add rate</button>` : ''}</td></tr>`;
    }).join('');
    return `${pageHeader('Unpriced usage', 'A request is never refused because a price is missing. The usage that could not be priced is recorded here, logged, and counted in the metric agw_unpriced_usage_total for alerts. It is not charged later when a price is added.')}
      <section class="panel flush" aria-labelledby="up-h"><div class="panel-head"><h2 id="up-h">By route and usage kind</h2><span class="sub">Last 30 days</span></div>
        ${listState(`<div class="table-wrap"><table class="data"><thead><tr><th scope="col">Route</th><th scope="col">Usage kind</th><th scope="col" class="n">Unpriced quantity</th><th scope="col" class="n">Requests</th><th scope="col">First seen</th><th scope="col">Last 7 days</th><th scope="col"><span class="visually-hidden">Action</span></th></tr></thead><tbody>${rows}</tbody></table></div>`, { what: 'unpriced usage', empty: ['Everything was priced', 'No unpriced usage in the last 30 days. If a route starts reporting a usage kind without a rate, it appears here.'] })}</section>`;
  }

  // Audit log --------------------------------------------------------------
  function auditTable(list) {
    return `<div class="table-wrap"><table class="data"><thead><tr><th scope="col">Time</th><th scope="col">Request</th><th scope="col">Caller</th><th scope="col">Model or tool</th><th scope="col">Outcome</th><th scope="col">Message the caller saw</th><th scope="col" class="n">Charge</th></tr></thead><tbody>
      ${list.map((a) => `<tr><td class="num">${esc(a.at)}</td><td><a class="mono-id" href="#/audit/request/${esc(a.id)}">${esc(a.id)}</a></td><td><span class="cell-stack"><span>${esc(a.caller)}</span><span class="muted">${esc(a.team)}</span></span></td><td>${esc(a.target)}</td>
        <td>${a.outcome === 'allowed' ? status('good', 'Allowed') : status('critical', 'Refused')}</td><td>${a.message ? esc(a.message) : a.unpriced ? status('warning', 'Partly unpriced') : '<span class="muted">—</span>'}</td><td class="n">${a.cost !== undefined ? money(a.cost, 4) : '<span class="muted">—</span>'}</td></tr>`).join('')}</tbody></table></div>`;
  }
  function audit() {
    const lead = settings.role === 'lead';
    const list = lead ? D.audit.filter((a) => a.team === role().team) : D.audit;
    const total = D.refusalCounts.reduce((s, r) => s + r.count, 0);
    const trends = { budget: [9, 12, 15, 11, 18, 20, 21], model: [2, 1, 3, 2, 4, 9, 17], policy: [12, 15, 11, 14, 13, 16, 14], tool: [0, 0, 1, 0, 0, 0, 4], blocked: [0, 0, 0, 0, 0, 0, 2] };
    return `${pageHeader('Audit log', lead ? `Decisions for team ${esc(role().team)}. Every decision is recorded before the caller is answered and kept unchanged for six months.` : 'Every decision is recorded before the caller is answered and kept unchanged for six months.')}
      <div class="filters" role="search" aria-label="Search decisions">
        <div class="field"><label for="a-caller">Caller</label><input id="a-caller" class="input" type="search" placeholder="User or agent"></div>
        ${lead ? '' : '<div class="field"><label for="a-team">Team</label><select id="a-team" class="input"><option>Any team</option><option>ml-platform</option><option>research</option><option>support</option><option>data-eng</option><option>growth</option></select></div>'}
        <div class="field"><label for="a-target">Model, MCP server or tool</label><input id="a-target" class="input" type="search"></div>
        <div class="field"><label for="a-out">Outcome</label><select id="a-out" class="input"><option>Any</option><option>Allowed</option><option>Refused</option></select></div>
        <div class="field"><label for="a-reason">Refusal reason</label><select id="a-reason" class="input"><option>Any</option>${D.refusalCounts.map((r) => `<option>${esc(r.label)}</option>`).join('')}</select></div>
        <div class="field"><label for="a-from">From (UTC)</label><input id="a-from" class="input" type="datetime-local" value="2026-12-20T00:00"></div>
        <div class="field"><label for="a-to">To (UTC)</label><input id="a-to" class="input" type="datetime-local" value="2026-12-20T14:30"></div>
      </div>
      ${lead ? '' : `<section class="panel" aria-labelledby="ref-h"><div class="panel-head"><h2 id="ref-h">Refusals by reason</h2><span class="sub">Last 24 hours, ${total} in total; trend is the last 7 days</span></div>
        <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Reason</th><th scope="col" class="n">Last 24 hours</th><th scope="col">Last 7 days</th></tr></thead><tbody>
        ${D.refusalCounts.map((r) => `<tr><th scope="row">${status('critical', r.label)}</th><td class="n">${r.count}</td><td>${sparkline(trends[r.reason], `${r.label} per day for the last 7 days: ${trends[r.reason].join(', ')}`)}</td></tr>`).join('')}</tbody></table></div></section>`}
      <section class="panel flush section-gap" aria-labelledby="dec-h"><div class="panel-head"><h2 id="dec-h">Decisions</h2><span class="sub">Newest first</span></div>
        ${listState(auditTable(list), { what: 'decisions', empty: ['No decisions match', 'Nothing matches these filters in this time range. Widen the time range or clear a filter.'], emptyAction: '<button class="btn" type="button">Clear filters</button>' })}
        <div class="pager"><span>Showing 1 to ${list.length} of 2,184</span><span><button class="btn sm" type="button" disabled>Previous</button> <button class="btn sm" type="button">Next</button></span></div></section>`;
  }

  function requestTrail(id) {
    const t = D.trail;
    const a = D.audit.find((x) => x.id === id) || D.audit[0];
    if (settings.role === 'lead' && a.team !== role().team) return refusalPage('You can\'t view this request', `It belongs to team ${a.team}. Team leads see requests from their own teams only.`);
    const isFull = a.id === t.id;
    const r = routeById(t.route);
    const lines = t.charge.map((c) => ({ ...c, amount: (c.qty * c.rate) / 1e6 }));
    const sum = lines.reduce((s, l) => s + l.amount, 0);
    const steps = isFull ? t.steps : [
      { at: a.at, title: 'Caller identified', detail: `User ${a.caller}, team ${a.team}.` },
      { at: a.at, title: a.outcome === 'allowed' ? 'Allowed' : 'Refused', detail: a.message || 'All checks passed.' },
    ];
    return `${pageHeader(`Request ${a.id}`, `${esc(a.caller)} (${esc(a.team)}) asked for ${esc(a.target)} at ${esc(a.at)} UTC on 20 Dec 2026.`, a.outcome === 'allowed' ? status('good', 'Allowed') : status('critical', 'Refused'), crumbs([['#/audit', 'Audit log'], ['', a.id]]))}
      <div class="grid span-main">
        <section class="panel" aria-labelledby="steps-h"><div class="panel-head"><h2 id="steps-h">Decision trail</h2><span class="sub">In the order they happened</span></div>
          <ol class="timeline">${steps.map((s, i) => `<li class="${i === steps.length - 1 ? 'is-current' : ''}"><p class="when">${esc(s.title)}</p><p class="what num">${esc(s.at)}</p><p>${esc(s.detail)}</p></li>`).join('')}</ol></section>
        ${isFull ? `<section class="panel flush" aria-labelledby="chg-h"><div class="panel-head"><h2 id="chg-h">Charge</h2><span class="sub">Price version pv_311, ${esc(r.provider)}</span></div>
          <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Usage kind</th><th scope="col" class="n">Count</th><th scope="col" class="n">Rate per 1M</th><th scope="col" class="n">Amount</th></tr></thead><tbody>
          ${lines.map((l) => `<tr><th scope="row">${esc(kindLabel(l.kind))}</th><td class="n">${count(l.qty)}</td><td class="n">${rate(l.rate)}</td><td class="n">${money(l.amount, 4)}</td></tr>`).join('')}</tbody>
          <tfoot><tr><th scope="row" colspan="3">Total charged</th><td class="n">${money(sum, 4)}</td></tr></tfoot></table></div>
          <p class="muted panel-note">Request detail is kept for 7 days; after that only daily, weekly and monthly totals remain.</p></section>` : ''}
      </div>`;
  }

  // Tool reviews -----------------------------------------------------------
  function toolReviews() {
    const rows = D.toolReviews.map((t) => `<tr><th scope="row">${esc(t.server)}</th><td>${esc(t.tool)}</td><td>${t.change === 'New' ? '<span class="tag">New tool</span>' : '<span class="tag">Changed definition</span>'}</td><td>${esc(t.first)}</td><td class="n">${t.blocked}</td><td>${status('pending', 'Pending review')}</td><td><a class="btn sm primary" href="#/tool-reviews/${t.id}">Review</a></td></tr>`).join('');
    return `${pageHeader('Tool reviews', 'A new or changed MCP tool stays hidden from callers until an admin approves that exact definition.')}
      <section class="panel flush" aria-labelledby="q-h"><div class="panel-head"><h2 id="q-h">Waiting for review</h2><span class="sub">Oldest first</span></div>
        ${listState(`<div class="table-wrap"><table class="data"><thead><tr><th scope="col">MCP server</th><th scope="col">Tool</th><th scope="col">Change</th><th scope="col">First seen</th><th scope="col" class="n">Calls refused</th><th scope="col">Status</th><th scope="col"><span class="visually-hidden">Action</span></th></tr></thead><tbody>${rows}</tbody></table></div>`, { what: 'tool reviews', empty: ['No tools waiting', 'Every tool definition callers can see has been approved. New and changed definitions appear here as soon as a server reports them.'] })}</section>`;
  }
  function diffBlock(lines) {
    return `<pre class="def">${lines.map((l) => (l.startsWith('+') ? `<span class="add"><span class="visually-hidden">Added: </span>${esc(l.slice(1))}</span>` : l.startsWith('-') ? `<span class="del"><span class="visually-hidden">Removed: </span>${esc(l.slice(1))}</span>` : `${esc(l)}\n`)).join('')}</pre>`;
  }
  function toolReview(id) {
    const t = D.toolReviews.find((x) => x.id === id);
    if (!t) return notFound();
    const oldLines = t.before ? t.before : ['(No approved version: this tool is new)'];
    const newLines = t.after;
    return `${pageHeader(`${t.server} / ${t.tool}`, `${t.change === 'New' ? 'New tool' : 'Changed definition'}, first seen ${esc(t.first)}. ${t.blocked ? `${t.blocked} calls refused while it waits.` : ''}`, `<button class="btn danger" type="button" data-action="tool-decide" data-decision="reject">Reject</button><button class="btn primary" type="button" data-action="tool-decide" data-decision="approve">${icon('check')}Approve this definition</button>`, crumbs([['#/tool-reviews', 'Tool reviews'], ['', `${t.server} / ${t.tool}`]]))}
      <p class="untrusted">${icon('info', 'icon sm')} Definitions come from the MCP server and are shown as plain text. They are never run, rendered or followed as instructions.</p>
      <div class="grid cols-2">
        <section class="panel" aria-labelledby="old-h"><div class="panel-head"><h2 id="old-h">Last approved</h2></div>${diffBlock(oldLines)}</section>
        <section class="panel" aria-labelledby="new-h"><div class="panel-head"><h2 id="new-h">New definition</h2></div>${diffBlock(newLines)}
          <div class="diff-key"><span>Highlighted with a green bar: added</span><span>Struck through with a red bar: removed</span></div></section>
      </div>
      <p class="muted section-gap">If the server changes this definition again while you review, your decision is refused and the newer definition is shown.</p>`;
  }

  // Change history ---------------------------------------------------------
  function changeHistory() {
    const list = D.history;
    return `${pageHeader('Change history', 'Every change by people, agents and trusted sources, recorded in the same transaction as the change.', `<button class="btn" type="button" data-action="toast" data-msg="Exported change-history.csv">${icon('download')}Export CSV</button>`)}
      <div class="filters" role="search" aria-label="Search changes">
        <div class="field"><label for="h-actor">Actor</label><select id="h-actor" class="input"><option>Anyone</option><option>People</option><option>Agents</option><option>Trusted sources</option></select></div>
        <div class="field grow"><label for="h-name">Name</label><input id="h-name" class="input" type="search" placeholder="For example erin or price-scout"></div>
        <div class="field"><label for="h-kind">Kind of change</label><select id="h-kind" class="input"><option>Any</option><option>Budgets</option><option>Prices and proposals</option><option>Models and groups</option><option>Role mappings</option><option>Agent permissions</option><option>Blocks</option><option>Tool reviews</option><option>Imports</option></select></div>
        <div class="field"><label for="h-from">From (UTC)</label><input id="h-from" class="input" type="date" value="2026-12-17"></div>
        <div class="field"><label for="h-to">To (UTC)</label><input id="h-to" class="input" type="date" value="2026-12-20"></div>
      </div>
      <section class="panel flush" aria-labelledby="ch-h"><div class="panel-head"><h2 id="ch-h">Changes</h2><span class="sub">Newest first</span></div>
        ${listState(`<ul class="events">${list.map((h) => `<li><time>${esc(h.at)}</time><span class="actor-icon" title="${h.actorKind}">${actorIcon(h.actorKind)}<span class="visually-hidden">${esc(h.actorKind)}</span></span>
          <div><p class="line1">${esc(h.what)}</p><p class="line2">${esc(h.actor)}${h.actorKind === 'agent' ? ' (agent)' : ''} through ${esc(h.via)}. <a href="${h.link}">Open</a></p>
          <p class="before-after"><span class="visually-hidden">Before:</span><span class="before">${esc(h.before)}</span>${icon('chevron-right', 'icon sm')}<span class="visually-hidden">After:</span><span class="after">${esc(h.after)}</span></p></div></li>`).join('')}</ul>`, { what: 'changes', empty: ['No changes match', 'Nobody changed anything matching these filters in this time range.'] })}</section>`;
  }

  // Access -----------------------------------------------------------------
  function access() {
    const sets = D.permissionSets;
    return `${pageHeader('Access', 'Product roles come from identity-provider claims. Changes apply on every instance within about a second and are recorded in the change history.')}
      <section class="panel flush" aria-labelledby="rm-h"><div class="panel-head"><h2 id="rm-h">Role mappings</h2><span class="sub">Seeded from the settings file at first start</span><span class="end"><button class="btn sm primary" type="button" data-action="toast" data-msg="New mapping: pick a claim, a value and a product role.">${icon('plus')}Add mapping</button></span></div>
        <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Claim</th><th scope="col">Value</th><th scope="col">Product role</th><th scope="col">Scope</th><th scope="col">Added</th><th scope="col"><span class="visually-hidden">Actions</span></th></tr></thead><tbody>
        ${D.roleMappings.map((m) => `<tr><td class="mono-id">${esc(m.claim)}</td><th scope="row" class="mono-id">${esc(m.value)}</th><td>${esc(m.role)}</td><td>${esc(m.scope)}</td><td class="muted">${esc(m.added)}</td><td><button class="btn sm" type="button" data-action="toast" data-msg="Editing a mapping opens a drawer.">${icon('pencil')}Change</button></td></tr>`).join('')}</tbody></table></div></section>
      <section class="panel flush section-gap" aria-labelledby="ag-h"><div class="panel-head"><h2 id="ag-h">Agent permissions</h2><span class="sub">Agents sign in with client credentials and see only the MCP tools their sets allow</span><span class="end"><button class="btn sm" type="button" data-action="toast" data-msg="New agent: enter its client ID from the identity provider. It starts with Read and Propose prices.">${icon('plus')}Add agent</button></span></div>
        <div class="table-wrap"><table class="data"><caption>New agents get Read and Propose prices by default.</caption><thead><tr><th scope="col">Agent</th>${sets.map((s) => `<th scope="col">${esc(s.label)}</th>`).join('')}<th scope="col">Last call</th></tr></thead><tbody>
        ${D.agents.map((a) => `<tr><th scope="row"><span class="cell-stack"><span>${esc(a.name)}</span><span class="muted mono-id">${esc(a.client)}</span></span></th>${sets.map((s) => `<td><label class="checkbox"><input type="checkbox" data-action="toggle-perm" ${a.sets.includes(s.key) ? 'checked' : ''}><span class="visually-hidden">${esc(s.label)} for ${esc(a.name)}</span></label></td>`).join('')}<td class="muted">${esc(a.last)}</td></tr>`).join('')}</tbody></table></div>
        <div class="table-wrap"><table class="data"><caption>What each permission set allows</caption><thead><tr><th scope="col">Set</th><th scope="col">MCP tools</th><th scope="col">For a new agent</th></tr></thead><tbody>
          ${sets.map((s) => `<tr><th scope="row">${esc(s.label)}</th><td>${esc(s.tools)}</td><td>${s.default ? status('good', 'Granted') : status('neutral', 'Not granted')}</td></tr>`).join('')}
          <tr><th scope="row">Never available to agents</th><td>Approve MCP tool definitions; change role mappings or agent permissions</td><td>${status('critical', 'Not allowed')}</td></tr></tbody></table></div>
        <p class="muted panel-note">Approving tool definitions and granting permissions stay with people, so an agent can never widen its own reach or approve the tools agents call.</p></section>`;
  }

  // My usage ---------------------------------------------------------------
  function myUsage() {
    const me = role().user === 'dave' || settings.role === 'developer' ? 'dave' : role().user;
    const mine = D.budgets.filter((b) => b.owner === 'dave' || b.id === 'b-ml-m');
    const routes = D.routes.filter((r) => D.myUsage.models.includes(r.model));
    const reqs = D.audit.filter((a) => a.caller === 'dave');
    return `${pageHeader('My usage', `Signed in as ${esc(me)}. What you may use, what it costs, and how much budget you have left. Times are UTC.`)}
      ${me !== 'dave' ? `<div class="callout callout--pending">${status('pending', 'Sample')}<p>This prototype shows dave's usage for every role so the screen can be reviewed.</p></div>` : ''}
      <section class="certificate ${me !== 'dave' ? 'section-gap' : ''}" aria-label="Your spending">
        <div><p class="figure-label">You spent this month</p><p class="figure md">${money(D.myUsage.month)}</p><p class="figure-note">1 to 20 December</p></div>
        <div><p class="figure-label">You spent today</p><p class="figure md">${money(D.myUsage.today)}</p><p class="figure-note">Since 00:00 UTC</p></div>
        <div><p class="figure-label">Your refused requests today</p><p class="figure md">1</p><p class="figure-note">Model not approved, see below</p></div>
      </section>
      <div class="grid span-main">
        <section class="panel" aria-labelledby="mb-h"><div class="panel-head"><h2 id="mb-h">Budgets that apply to you</h2></div>
          ${mine.map((b) => `<div class="meter-row"><span class="who">${esc(b.owner === 'dave' ? 'Your' : `Team ${b.owner}`)} ${esc(b.period.toLowerCase())} budget</span><span class="vals num">${budgetWords(b)}</span><span class="meter">${meterFluid(pct(b))}</span><span class="muted num">${money(Math.max(b.limit - b.spent, 0))} left of ${money(b.limit)}</span><span class="muted">Resets ${esc(b.resets)}</span></div>`).join('')}</section>
        <section class="panel" aria-labelledby="why-h"><div class="panel-head"><h2 id="why-h">If a request is refused</h2></div>
          <p>The message names the reason: not allowed by policy, budget used up (with its reset time), model not approved, tool not reviewed, or blocked. The same message appears in your requests below.</p></section>
      </div>
      <section class="panel flush section-gap" aria-labelledby="mm-h"><div class="panel-head"><h2 id="mm-h">Models you may use</h2><span class="sub">Current prices, dollars per million tokens</span></div>
        <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Model</th><th scope="col">Provider route</th><th scope="col" class="n">Input</th><th scope="col" class="n">Output</th><th scope="col" class="n">Cache read</th></tr></thead><tbody>
        ${routes.map((r) => `<tr><th scope="row">${esc(r.model)}</th><td>${esc(r.provider)}</td>${['input', 'output', 'cache_read'].map((k) => rateCell(r, k)).join('')}</tr>`).join('')}</tbody></table></div></section>
      <section class="panel flush section-gap" aria-labelledby="mr-h"><div class="panel-head"><h2 id="mr-h">Your recent requests</h2></div>${listState(auditTable(reqs), { what: 'your requests', empty: ['No requests yet', 'Requests you send through the gateway appear here within about 10 seconds, including refusals and their reasons.'] })}</section>`;
  }

  // System health ----------------------------------------------------------
  function health() {
    const h = D.health;
    return `${pageHeader('System health', 'Both companion instances, usage-report delay, and whether reports were lost or counted twice. Updated every 10 seconds.')}
      <div class="instances">${h.instances.map((i) => `<section class="panel" aria-labelledby="${i.name}-h"><div class="panel-head"><h2 id="${i.name}-h">${esc(i.name)}</h2>${status('good', 'Healthy')}<span class="sub">Version ${esc(i.version)}</span></div>
        <div class="kv"><div><span class="k">Up for</span><span class="v">${esc(i.up)}</span></div><div><span class="k">Checks per second</span><span class="v">${i.checks}</span></div><div><span class="k">Check time, median</span><span class="v">${esc(i.p50)}</span></div><div><span class="k">Slowest 1%</span><span class="v">${esc(i.p99)}</span></div></div>
        ${i.note ? `<p class="muted section-gap">${esc(i.note)}</p>` : ''}</section>`).join('')}</div>
      <div class="grid span-main section-gap">
        <section class="panel flush" aria-labelledby="rc-h"><div class="panel-head"><h2 id="rc-h">Report reconciliation</h2><span class="sub">Gateway counters against recorded counts, last 24 hours</span></div>
          <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Count</th><th scope="col" class="n">Gateway</th><th scope="col" class="n">Recorded</th><th scope="col">Result</th></tr></thead><tbody>
          ${h.recon.map((r) => `<tr><th scope="row">${esc(r.what)}</th><td class="n">${r.gateway === null ? '—' : count(r.gateway)}</td><td class="n">${count(r.companion)}</td><td><span class="cell-stack">${status(r.state, r.state === 'good' ? 'Match' : 'Lost reports')}<span class="muted">${esc(r.note)}</span></span></td></tr>`).join('')}</tbody></table></div></section>
        <section class="panel" aria-labelledby="dl-h"><div class="panel-head"><h2 id="dl-h">Usage-report delay</h2><span class="sub">Last hour</span></div>
          <div class="kv"><div><span class="k">Median</span><span class="v">${esc(h.delay.p50)}</span></div><div><span class="k">95th percentile</span><span class="v">${esc(h.delay.p95)}</span></div><div><span class="k">Longest</span><span class="v">${esc(h.delay.max)}</span></div></div>
          <p class="muted section-gap">Request detail is kept for 7 days, longer than any expected report delay.</p></section>
      </div>
      <section class="panel flush section-gap" aria-labelledby="jb-h"><div class="panel-head"><h2 id="jb-h">Jobs</h2></div>
        <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Job</th><th scope="col">Status</th><th scope="col">Last run</th><th scope="col">Result</th></tr></thead><tbody>
        ${h.jobs.map((j) => `<tr><th scope="row">${esc(j.name)}</th><td>${j.state === 'good' ? status('good', 'Healthy') : status('critical', 'Failing')}</td><td>${esc(j.last)}</td><td>${esc(j.note)}</td></tr>`).join('')}</tbody></table></div></section>
      <section class="panel flush section-gap" aria-labelledby="rt-h"><div class="panel-head"><h2 id="rt-h">Retention</h2><span class="sub">Settings; each roll-up is built from the level below before that level expires</span></div>
        <div class="table-wrap"><table class="data"><thead><tr><th scope="col">Level</th><th scope="col">Holds</th><th scope="col" class="n">Kept for</th></tr></thead><tbody>
        <tr><th scope="row">Request detail</th><td>Every charge with its counts, route and price version</td><td class="n">7 days</td></tr>
        <tr><th scope="row">Daily roll-up</th><td>Totals per day by user, team, organization, model and route</td><td class="n">14 months</td></tr>
        <tr><th scope="row">Weekly roll-up</th><td>Totals per week, Monday start</td><td class="n">27 months</td></tr>
        <tr><th scope="row">Monthly roll-up</th><td>Totals per calendar month, built from days</td><td class="n">38 months</td></tr></tbody></table></div></section>`;
  }

  // Refusal and not found ---------------------------------------------------
  function refusalPage(title, text) {
    return `<div class="refusal">${pageHeader(title, '')}<div class="callout callout--critical">${status('critical', 'Not allowed')}<p>${esc(text)}</p></div><p class="section-gap"><a class="btn" href="#/${homeFor(settings.role)}">Go to your start page</a></p></div>`;
  }
  function notFound() {
    return `${pageHeader('Page not found', 'That address does not match a screen.')}<p><a class="btn" href="#/${homeFor(settings.role)}">Go to your start page</a></p>`;
  }

  // ---------- Frame ----------
  function renderSidebar(active) {
    const r = settings.role;
    const groups = [...new Set(SCREENS.map((s) => s.group))];
    const seal = document.documentElement.dataset.theme === 'dark' ? 'assets/seal-dark.svg' : 'assets/seal.svg';
    $('#sidebar').innerHTML = `<a class="brand" href="#/${homeFor(r)}"><img src="${seal}" alt="" width="64" height="64"><span class="brand-name">agentgateway-plus-plugins<span class="brand-sub">Admin</span></span></a>
      ${groups.map((g) => {
        const items = SCREENS.filter((s) => s.group === g && s.roles.includes(r));
        if (!items.length) return '';
        const gid = `nav-${g.replace(/\W+/g, '-').toLowerCase()}`;
        return `<div class="nav-group"><h2 id="${gid}">${esc(g)}</h2><ul aria-labelledby="${gid}">${items.map((s) => `<li><a class="nav-link" href="#/${s.path}" ${s.path === active ? 'aria-current="page"' : ''}>${icon(s.icon)}<span>${esc(s.title)}</span>${s.count && r === 'admin' ? `<span class="nav-count" aria-label="${s.count()} waiting">${s.count()}</span>` : ''}</a></li>`).join('')}</ul></div>`;
      }).join('')}`;
  }
  function renderToolbar() {
    const r = role();
    const opt = (v, l, cur) => `<option value="${v}" ${v === cur ? 'selected' : ''}>${l}</option>`;
    $('#toolbar').innerHTML = `<button class="btn sm menu-button" type="button" data-action="menu" aria-expanded="false" aria-controls="sidebar">Menu</button>
      <span class="proto-tag">Prototype with sample data</span>
      <span class="spacer"></span>
      <label>View as <select class="input compact" id="set-role">${Object.values(D.roles).map((x) => opt(x.key, x.label, settings.role)).join('')}</select></label>
      <label>Theme <select class="input compact" id="set-theme">${opt('system', 'System', settings.theme)}${opt('light', 'Light', settings.theme)}${opt('dark', 'Dark', settings.theme)}</select></label>
      <label>Meter fills <select class="input compact" id="set-fills">${opt('engraved', 'Engraved', settings.fills)}${opt('plain', 'Plain', settings.fills)}</select></label>
      <label>List state <select class="input compact" id="set-demo">${opt('', 'With data', settings.demo || '')}${opt('empty', 'Empty', settings.demo || '')}${opt('loading', 'Loading', settings.demo || '')}${opt('error', 'Error', settings.demo || '')}</select></label>
      <span class="user-chip">${icon('user')}<span>${esc(r.user)}<span class="role">${esc(r.label)}</span></span></span>
      <a class="btn sm ghost" href="sign-in.html?theme=${esc(settings.theme)}">${icon('log-out')}Sign out</a>`;
  }

  function route() {
    const hash = location.hash.replace(/^#\/?/, '') || homeFor(settings.role);
    const parts = hash.split('/');
    const screen = SCREENS.find((s) => s.path === parts[0]);
    let html; let active = parts[0]; let title;
    if (!screen) { html = notFound(); title = 'Page not found'; } else if (!screen.roles.includes(settings.role)) {
      html = refusalPage(`You can't open ${screen.title}`, `Your role, ${role().label.toLowerCase()}, does not include ${screen.title}. Ask a platform admin if you need it.`);
      title = screen.title;
    } else if (parts[0] === 'prices' && parts[1] === 'route') { html = routeDetail(parts[2]); title = 'Price route'; } else if (parts[0] === 'audit' && parts[1] === 'request') { html = requestTrail(parts[2]); title = 'Request'; } else if (parts[0] === 'tool-reviews' && parts[1]) { html = toolReview(parts[1]); title = 'Tool review'; } else if (parts[0] === 'people' && parts[1] === 'team') { html = teamDetail(decodeURIComponent(parts[2] || '')); title = 'Team'; } else { html = screen.render(); title = screen.title; }
    return { html, active, title };
  }

  let firstRender = true;
  function render({ focus = true } = {}) {
    applyTheme();
    const { html, active, title } = route();
    renderSidebar(active);
    renderToolbar();
    $('#main').innerHTML = html;
    document.title = `${title}: agentgateway-plus-plugins admin (prototype)`;
    bindPage();
    if (focus && !firstRender) { $('#main').focus(); $('#live').textContent = `${title} page`; }
    firstRender = false;
    $('#app').classList.remove('nav-open');
  }

  // ---------- Overlays ----------
  let lastFocus = null;
  function trapFocus(container) {
    container.addEventListener('keydown', (e) => {
      if (e.key !== 'Tab') return;
      const f = $$('a[href], button:not([disabled]), input:not([disabled]), select, textarea, [tabindex="0"]', container).filter((el) => el.offsetParent !== null);
      if (!f.length) return;
      const first = f[0]; const last = f[f.length - 1];
      if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); } else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
    });
  }
  function openDrawer(title, sub, body, foot) {
    lastFocus = document.activeElement;
    $('#overlay-root').innerHTML = `<div class="scrim" data-action="close-overlay"></div><aside class="drawer" role="dialog" aria-modal="true" aria-labelledby="drawer-title"><div class="drawer-head"><div><h2 id="drawer-title">${esc(title)}</h2><p>${esc(sub)}</p></div><button class="icon-btn" type="button" data-action="close-overlay" aria-label="Close">${icon('x')}</button></div><div class="drawer-body">${body}</div><div class="drawer-foot">${foot}</div></aside>`;
    const d = $('.drawer');
    trapFocus(d);
    const first = $('input, select, textarea', d) || $('button', d);
    first.focus();
  }
  function openDialog(title, text, confirmLabel, { danger = false, field = null, onConfirm } = {}) {
    lastFocus = document.activeElement;
    $('#overlay-root').innerHTML = `<dialog class="dialog" aria-labelledby="dlg-title"><div class="dialog-band" aria-hidden="true"></div><div class="dialog-body"><h2 id="dlg-title">${esc(title)}</h2><p>${esc(text)}</p>${field || ''}</div><div class="dialog-foot"><button class="btn" type="button" data-action="close-overlay">Cancel</button><button class="btn ${danger ? 'danger' : 'primary'}" type="button" id="dlg-ok">${esc(confirmLabel)}</button></div></dialog>`;
    const dlg = $('dialog.dialog');
    dlg.showModal();
    dlg.addEventListener('close', () => closeOverlay());
    $('#dlg-ok').addEventListener('click', () => { closeOverlay(); if (onConfirm) onConfirm(); });
  }
  function closeOverlay() {
    const dlg = $('dialog.dialog');
    if (dlg && dlg.open) dlg.close();
    $('#overlay-root').innerHTML = '';
    if (lastFocus && document.contains(lastFocus)) lastFocus.focus();
  }
  function toast(msg) {
    const old = $('.toast'); if (old) old.remove();
    const el = document.createElement('div');
    el.className = 'toast'; el.setAttribute('role', 'status');
    el.innerHTML = `${icon('check')}<span>${esc(msg)}</span>`;
    document.body.appendChild(el);
    setTimeout(() => el.remove(), 4000);
  }

  // ---------- Tooltips for chart columns ----------
  function showTip(el, x, y) {
    const data = JSON.parse(el.getAttribute('data-tt'));
    const tip = $('#tooltip');
    tip.innerHTML = `<div class="tt-title">${esc(data.t)}: ${money(data.total)}</div>${data.rows.slice().reverse().map(([n, c, v]) => `<div class="tt-row"><span><span class="swatch ${c}"></span>${esc(n)}</span><span class="num">${money(v)}</span></div>`).join('')}`;
    tip.hidden = false;
    const r = tip.getBoundingClientRect();
    tip.style.left = `${Math.min(x + 12, innerWidth - r.width - 8)}px`;
    tip.style.top = `${Math.max(8, y - r.height - 12)}px`;
  }
  function bindPage() {
    // A table wider than its panel scrolls sideways; make that region
    // reachable by keyboard and name it after its panel heading.
    $$('.table-wrap').forEach((w) => {
      if (w.scrollWidth > w.clientWidth + 1) {
        const heading = w.closest('section, details')?.querySelector('h2, summary');
        w.setAttribute('tabindex', '0');
        w.setAttribute('role', 'region');
        w.setAttribute('aria-label', `${heading ? heading.textContent.trim() : 'Table'}, scrolls sideways`);
      }
    });
    $$('.chart g.col').forEach((g) => {
      g.addEventListener('mousemove', (e) => showTip(g, e.clientX, e.clientY));
      g.addEventListener('mouseleave', () => { $('#tooltip').hidden = true; });
      g.addEventListener('focus', () => { const b = g.getBoundingClientRect(); showTip(g, b.right, b.top + 40); });
      g.addEventListener('blur', () => { $('#tooltip').hidden = true; });
    });
    const pd = $('#price-date');
    if (pd) pd.addEventListener('change', () => { ui.priceDate = pd.value; render({ focus: false }); $('#price-date').focus(); });
  }

  // ---------- CSV export: built from the same numbers the screen shows ----------
  function exportCsv() {
    const series = spendingSeries();
    const rows = [['team', ...D.days, 'total']];
    series.forEach((s) => rows.push([s.name, ...s.values.map((v) => v.toFixed(2)), s.values.reduce((a, b) => a + b, 0).toFixed(2)]));
    const csv = rows.map((r) => r.map((c) => (/[",\n]/.test(c) ? `"${c.replace(/"/g, '""')}"` : c)).join(',')).join('\n');
    const a = document.createElement('a');
    a.href = URL.createObjectURL(new Blob([csv], { type: 'text/csv' }));
    a.download = 'spending-by-team-2026-12-07-to-2026-12-20.csv';
    a.click();
    toast('Exported spending as CSV, with the same totals as the screen');
  }

  // ---------- Events ----------
  document.addEventListener('click', (e) => {
    const el = e.target.closest('[data-action]');
    if (!el) return;
    const a = el.dataset.action;
    const id = el.dataset.id;
    switch (a) {
      case 'close-overlay': closeOverlay(); break;
      case 'menu': { const open = $('#app').classList.toggle('nav-open'); el.setAttribute('aria-expanded', String(open)); if (open) $('.nav-link').focus(); break; }
      case 'toast': toast(el.dataset.msg); break;
      case 'retry': settings.demo = null; writeSettings(); render(); break;
      case 'export-csv': exportCsv(); break;
      case 'grain': ui.spendGrain = el.dataset.grain; render({ focus: false }); break;
      case 'people-tab': ui.peopleTab = el.dataset.tab; render({ focus: false }); $(`[data-tab="${ui.peopleTab}"]`).focus(); break;
      case 'edit-budget': budgetDrawer(id); break;
      case 'save-budget': {
        const input = $('#limit');
        if (!(parseFloat(input.value) >= 0) || input.value.trim() === '') { input.setAttribute('aria-invalid', 'true'); $('#limit-err').hidden = false; input.focus(); break; }
        closeOverlay(); toast('Budget saved. Every instance applies it within about a second.'); break;
      }
      case 'confirm-remove': openDialog('Remove this budget?', 'Spending for this owner will no longer be limited by it. The removal is recorded in the change history.', 'Remove budget', { danger: true, onConfirm: () => toast('Budget removed') }); break;
      case 'confirm-block': {
        const who = el.dataset.who;
        if (el.dataset.unblock) { openDialog(`Unblock ${who}?`, 'Their next request is checked normally again.', `Unblock ${who}`, { onConfirm: () => toast(`${who} unblocked`) }); break; }
        openDialog(`Block ${who}?`, 'Their next request is refused with the reason "Blocked", on every instance within about a second.', `Block ${who}`, { danger: true, field: '<div class="field section-gap"><label for="blk-reason">Reason (shown in the change history)</label><input id="blk-reason" class="input"></div>', onConfirm: () => toast(`${who} blocked`) });
        break;
      }
      case 'approve-model': openDialog(`Approve ${el.dataset.name}?`, 'Requests for this model are served from now on. Approving does not set a price; usage without a rate is recorded as unpriced.', 'Approve model', { onConfirm: () => toast(`${el.dataset.name} approved`) }); break;
      case 'propose': proposeDrawer(el.dataset.route, el.dataset.kind); break;
      case 'submit-proposal': closeOverlay(); toast('Proposal submitted. It is not in effect until someone else approves it.'); break;
      case 'approve': openDialog(`Approve ${id}?`, 'The new rates apply on every instance within about a second. Requests already allowed keep the price they were allowed at.', 'Approve', { onConfirm: () => toast(`${id} approved`) }); break;
      case 'schedule': openDialog(`Approve ${id} for a later time`, 'The new rates start at this time on every instance. Until then they are listed as scheduled.', 'Approve and schedule', { field: '<div class="field section-gap"><label for="sch-at">Start (UTC)</label><input id="sch-at" class="input" type="datetime-local" value="2027-01-01T00:00"></div>', onConfirm: () => toast(`${id} approved and scheduled for 1 Jan 2027, 00:00 UTC`) }); break;
      case 'reject': openDialog(`Reject ${id}?`, 'The proposer sees your reason. Nothing changes in the prices.', 'Reject proposal', { danger: true, field: '<div class="field section-gap"><label for="rej-why">Reason</label><textarea id="rej-why" class="input"></textarea></div>', onConfirm: () => toast(`${id} rejected`) }); break;
      case 'bulk-approve': openDialog(`Approve ${ui.selected.size} proposals?`, 'Each applies at its own start time. Your own proposals cannot be selected.', 'Approve selected', { onConfirm: () => toast(`${ui.selected.size} proposals approved`) }); break;
      case 'tool-decide': openDialog(el.dataset.decision === 'approve' ? 'Approve this exact definition?' : 'Reject this definition?', el.dataset.decision === 'approve' ? 'Callers can see and call the tool as defined here. Any later change needs a new review.' : 'The tool stays hidden from callers. The server owner sees the rejection in the change history.', el.dataset.decision === 'approve' ? 'Approve definition' : 'Reject definition', { danger: el.dataset.decision !== 'approve', onConfirm: () => toast(el.dataset.decision === 'approve' ? 'Definition approved' : 'Definition rejected') }); break;
      case 'price-now': ui.priceDate = ''; render({ focus: false }); break;
      default: break;
    }
  });
  document.addEventListener('change', (e) => {
    const t = e.target;
    if (t.id === 'set-role') { settings.role = t.value; writeSettings(); location.hash = `#/${homeFor(settings.role)}`; render(); }
    if (t.id === 'set-theme') { settings.theme = t.value; writeSettings(); render({ focus: false }); $('#set-theme').focus(); }
    if (t.id === 'set-fills') { settings.fills = t.value; writeSettings(); render({ focus: false }); $('#set-fills').focus(); }
    if (t.id === 'set-demo') { settings.demo = t.value || null; writeSettings(); render({ focus: false }); $('#set-demo').focus(); }
    if (t.dataset.action === 'select-proposal') {
      if (t.checked) ui.selected.add(t.dataset.id); else ui.selected.delete(t.dataset.id);
      const btn = $('#bulk-btn'); const n = ui.selected.size;
      btn.disabled = !n; btn.lastChild.textContent = `Approve selected${n ? ` (${n})` : ''}`;
    }
    if (t.id === 'sp-by') { ui.spendBy = t.value; toast(`Grouping by ${t.options[t.selectedIndex].text.toLowerCase()} (sample data shows teams)`); }
  });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') {
      if ($('.drawer')) closeOverlay();
      else if ($('#app').classList.contains('nav-open')) { $('#app').classList.remove('nav-open'); $('.menu-button').focus(); }
    }
  });
  window.addEventListener('hashchange', () => render());
  matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => { if (settings.theme === 'system') render({ focus: false }); });

  render();
})();
