// Shared navigation and session handling. Each page registers its own data and controls.
(() => {
  "use strict";
  const API = "/api/v1";
  const $ = (selector, root = document) => root.querySelector(selector);
  const ICONS = window.ICONS;
  const screens = new Map();
  let generation = 0;
  const esc = (v) => String(v ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const icon = (name, cls = 'icon') => `<svg class="${cls}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false">${ICONS[name] || ''}</svg>`;
  const money = (n, digits = Number(n) > 0 && Number(n) < 0.01 ? 9 : 2) => `$${Number(n).toLocaleString('en-US', { minimumFractionDigits: Math.min(2, digits), maximumFractionDigits: digits })}`;
  const count = (n) => Number(n).toLocaleString('en-US');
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

  // "Personal" is what a person or key without a team is called on screen. It is never a team.
  // A team that is really called that is written apart, as the spending export writes it.
  const teamLabel = team => team == null ? 'Personal' :
    /^personal( \(team\))*$/i.test(team) ? team + ' (team)' : team;
  // Every field where someone types a team name checks it here, so nobody names a team what
  // having none is called. A team of that name from an identity provider still works.
  function checkTeamName(name) {
    if (name.trim().toLowerCase() === 'personal') {
      throw new Error('“Personal” means no team, so it cannot be typed as a team name.');
    }
  }
  // What stops a key. A revoked key is only that: nothing else about it matters again.
  function keyStops(key) {
    if (key.revoked_at) return [['critical','Revoked']];
    const stops = [];
    if (key.blocked) stops.push(['critical','Blocked']);
    if (key.expires_at && Date.parse(key.expires_at) <= Date.now()) stops.push(['neutral','Expired']);
    return stops;
  }
  const keyWords = key => keyStops(key).map(([, word]) => word).join(', ') || 'Active';
  const keyState = key => (keyStops(key).length ? keyStops(key) : [['good','Active']])
    .map(([kind, word]) => status(kind, word)).join(' ');
  // The limited admin permissions a key or an agent can hold.
  const permissionSets = ['read','read_access','read_health','propose_prices','manage_budgets','remove_budgets',
    'manage_models','remove_models','approve_models','approve_prices','block_callers','manage_keys','review_tool_definitions','manage_tool_review_modes',
    'set_prices','read_spending','read_prices','read_own_usage','read_identity'];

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
  function hbars(rows, { cls = () => 's1', sub } = {}) {
    const max = Math.max(0.000000001, ...rows.map((r) => r.value));
    return `<ul class="hbar-list">${rows.map((r) => {
      const w = (r.value / max) * 100;
      // Rounded at the data end, square at the baseline: the second rect
      // covers the rounding on the left half.
      return `<li class="${r.sub ? 'has-sub' : ''}"><span class="name">${esc(r.name)}${r.sub ? `<span class="muted">${esc(r.sub)}</span>` : ''}</span><span class="chart"><svg aria-hidden="true" focusable="false"><rect class="${cls(r)}" x="0" y="0" width="${w.toFixed(2)}%" height="14" rx="3"/><rect class="${cls(r)}" x="0" y="0" width="${(w / 2).toFixed(2)}%" height="14"/></svg></span><span class="num">${money(r.value)}</span></li>`;
    }).join('')}</ul>`;
  }
  function pageHeader(title, sub, actions = '', crumbs = '') {
    return `<header class="page-header"><div class="titles">${crumbs}<h1>${esc(title)}</h1>${sub ? `<p>${sub}</p>` : ''}</div>${actions ? `<div class="actions">${actions}</div>` : ''}</header>`;
  }

  async function api(path, {method = 'GET', body, signal} = {}) {
    const headers = {Accept: 'application/json'};
    if (method !== 'GET') {
      headers['X-CSRF-Token'] = $('#csrf').value;
      headers['Idempotency-Key'] = crypto.randomUUID();
      if (body !== undefined) headers['Content-Type'] = 'application/json';
    }
    const response = await fetch(API + path, {method, headers, signal,
      body: body === undefined ? undefined : JSON.stringify(body), redirect: 'error'});
    if (response.status === 401) throw new Error('Your session has ended. Sign in again to continue.');
    if (response.status === 403) throw new Error('Your roles do not allow this operation.');
    if (response.status === 204) return null;
    const value = await response.json();
    if (!response.ok) throw Object.assign(new Error(value.error?.message || value.message || 'Could not complete this request.'), {status:response.status});
    return value;
  }

  async function all(path, key = 'items') {
    const rows = [];
    let after;
    do {
      const url = new URL(API + path, location.origin);
      if (after != null) url.searchParams.set('after', after);
      const page = await api(url.pathname.slice(API.length) + url.search);
      rows.push(...page[key]);
      after = page.next_after;
    } while (after != null);
    return rows;
  }

  // Columns are labels. Cells contain markup, so escape all values from the API.
  function table(title, columns, rows, empty = 'No records yet.') {
    return `<section class="panel flush section-gap" aria-label="${esc(title)}">
      <div class="panel-head"><h2>${esc(title)}</h2><span class="sub">${count(rows.length)} record${rows.length===1?'':'s'}</span></div>
      ${rows.length ? `<div class="table-wrap" role="region" tabindex="0" aria-label="${esc(title)} table">
      <table class="data"><thead><tr>${columns.map(c => `<th scope="col">${esc(c)}</th>`).join('')}</tr></thead>
      <tbody>${rows.map(row => `<tr>${row.map((cell,i) => i ? `<td>${cell}</td>` : `<th scope="row">${cell}</th>`).join('')}</tr>`).join('')}</tbody>
      </table></div>` : `<p class="panel">${esc(empty)}</p>`}</section>`;
  }

  function notify(message) { $('#notice').textContent = message; }
  // What to say on the page an action leads to.
  let arrival = '';
  // Open a page and say there what has happened.
  function go(hash, message) {
    if (location.hash === hash) { refresh(); notify(message); return; }
    arrival = message;
    location.hash = hash;
  }
  // A form over the page. None opens over another dialog, so a form that is slow to arrive takes
  // neither a secret nor what someone has typed since: it is then built aside, where its caller can
  // still set it up, and the page says it was not opened.
  function dialog(title, fields, action, save, tone = 'primary') {
    const modal = $('dialog[open]') ? document.createElement('dialog') : $('#dialog');
    modal.innerHTML = `<form><h2 id="dialog-title">${esc(title)}</h2>${fields}
      <p role="alert"></p><div class="actions"><button type="button" class="btn">Cancel</button>
      <button type="submit" class="btn ${tone}">${esc(action)}</button></div></form>`;
    $('.actions button[type=button]', modal).onclick = () => modal.close();
    $('form', modal).onsubmit = async event => {
      event.preventDefault();
      const form = event.currentTarget;
      const button = $('button[type=submit]', form);
      if (button.disabled) return;
      button.disabled = true;
      try {
        const page = location.hash;
        const answer = await save(new FormData(form));
        if (!form.isConnected) return;
        modal.close();
        // Null: `save` has shown what comes next, such as a new secret.
        if (answer === null) return;
        const message = answer || 'Saved.';
        if (location.hash !== page) { arrival = message; return; }
        refresh();
        notify(message);
      } catch (error) {
        $('[role=alert]',form).textContent = error.message;
      } finally { button.disabled = false; }
    };
    if (modal.isConnected) modal.showModal();
    else notify(title + ' was not opened over another dialog.');
    return modal;
  }

  // A key's secret, shown this once, in a dialog of its own. No form and no late answer opens
  // over it, replaces it or closes it: only the person does, or leaving the dashboard. A secret
  // that arrives meanwhile waits its turn. It is held only by the field, which closing empties
  // and removes: it goes into no address, browser storage or log.
  const secrets = [];
  function secretDialog(title, secret, closed) {
    secrets.push({title, secret, closed});
    if (secrets.length === 1) showSecret();
  }
  function showSecret() {
    const {title, secret} = secrets[0];
    const modal = $('#secret-dialog');
    modal.innerHTML = `<div class="stack"><h2 id="secret-title">${esc(title)}</h2>
      <p>Copy the secret now and keep it safe. It is shown once and cannot be shown again.</p>
      <label class="field">Secret<input class="input secret" readonly autocomplete="off" spellcheck="false"></label>
      <p role="status"></p>
      <div class="actions"><button type="button" class="btn" data-copy>Copy</button>
      <button type="button" class="btn primary" data-done>Done</button></div></div>`;
    const field = $('input', modal);
    field.value = secret;
    modal.addEventListener('close', () => {
      field.value = '';
      modal.replaceChildren();
      secrets.shift()?.closed();
      if (secrets.length) showSecret();
    }, {once: true});
    $('[data-copy]', modal).onclick = async () => {
      const note = $('[role=status]', modal);
      try {
        await navigator.clipboard.writeText(field.value);
        note.textContent = 'Copied.';
      } catch {
        field.select();
        note.textContent = 'The browser did not allow copying. Copy the selected secret with your keyboard.';
      }
    };
    $('[data-done]', modal).onclick = () => modal.close();
    modal.showModal();
    field.focus();
    field.select();
  }

  function theme() {
    const choice = $('#theme').value;
    const dark = choice === 'dark' || (choice === 'system' && matchMedia('(prefers-color-scheme:dark)').matches);
    document.documentElement.dataset.theme = dark ? 'dark' : 'light';
    const seal = $('.brand img');
    if (seal) seal.src = dark ? '/ui/seal-dark.svg' : '/ui/seal.svg';
  }
  function menu(open) {
    $('#app').classList.toggle('nav-open', open);
    $('#menu').setAttribute('aria-expanded', String(open));
    if (open) $('.brand')?.focus();
  }
  function sidebar(visible, current) {
    const groups = [...new Set(visible.map(s => s.group))];
    $('#sidebar').innerHTML = `<a class="brand" href="#/${visible[0].path}"><img src="/ui/seal.svg" alt="" width="64" height="64">
      <span class="brand-name">agentgateway-plus-plugins<span class="brand-sub">Admin</span></span></a>
      ${groups.map(group => `<div class="nav-group"><h2>${esc(group)}</h2><ul>
        ${visible.filter(s=>s.group === group).map(s => `<li><a class="nav-link" href="#/${s.path}" ${s===current?'aria-current="page"':''}>${icon(s.icon)}${esc(s.title)}</a></li>`).join('')}
      </ul></div>`).join('')}`;
    theme();
    menu(false);
  }

  async function refresh() {
    const active = ++generation;
    const main = $('#main');
    $('#dialog').close();
    main.innerHTML = '<p role="status">Loading…</p>';
    notify('');
    try {
      const me = await api('/me');
      if (active !== generation) return;
      const visible = [...screens.values()].filter(s => s.roles.some(r => me.roles.includes(r)));
      if (!visible.length) throw new Error('No dashboard pages are available for your roles.');
      $('#who').textContent = `Signed in as ${me.admin} (${me.roles.join(', ')}).`;
      const [path, search] = location.hash.slice(2).split('?');
      const [name, ...parts] = (path || visible[0].path).split('/').map(decodeURIComponent);
      const screen = screens.get(name);
      sidebar(visible, screen);
      if (!visible.includes(screen)) throw new Error('Your roles do not allow this page.');
      document.title = screen.title + ' · agentgateway-plus-plugins';
      const result = await screen.render({me, parts, query: new URLSearchParams(search)});
      if (active !== generation) return;
      main.innerHTML = typeof result === 'string' ? result : result.html;
      result.bind?.(main);
    } catch (error) {
      if (active !== generation) return;
      main.innerHTML = pageHeader('Unable to open this page', esc(error.message)) +
        '<button type="button" class="btn" id="retry">Try again</button> <a href="/dashboard">Sign in again</a>';
      $('#retry').onclick = refresh;
    }
    main.focus();
  }
  window.dashboard = Object.freeze({
    register: screen => screens.set(screen.path, screen),
    api, all, $, esc, money, count, icon, status, meterFluid, hbars, pageHeader, table, dialog, notify, refresh,
    go, secretDialog, teamLabel, checkTeamName, keyStops, keyState, keyWords, permissionSets,
  });
  if (!$('#csrf').value) { location.replace('/dashboard'); return; }
  $('#skip').onclick = event => { event.preventDefault(); $('#main').focus(); };
  $('#menu').onclick = () => menu(!$('#app').classList.contains('nav-open'));
  document.addEventListener('keydown', event => {
    if (event.key === 'Escape' && $('#app').classList.contains('nav-open')) { menu(false); $('#menu').focus(); }
  });
  $('#theme').value = localStorage.getItem('agw-theme') || 'system';
  $('#theme').onchange = () => { localStorage.setItem('agw-theme', $('#theme').value); theme(); };
  matchMedia('(prefers-color-scheme:dark)').addEventListener('change', theme);
  theme();
  addEventListener('hashchange', () => { refresh(); notify(arrival); arrival = ''; });
  // A page kept for the back button must keep no secret and no dialog.
  addEventListener('pagehide', () => {
    secrets.length = 0;
    for (const field of document.querySelectorAll('dialog input')) field.value = '';
    $('#secret-dialog').replaceChildren();
    $('#secret-dialog').close();
    $('#dialog').close();
    $('#dialog').replaceChildren();
  });
  addEventListener('DOMContentLoaded', refresh, {once:true});
})();
