// The catalog uses the same version checks as the admin API. Keep the versions
// that the person saw until they confirm an action.
(() => {
  "use strict";
  const {register, api, all, $, esc, status, pageHeader, table, dialog, notify} = window.dashboard;
  const readers = ['admin', 'viewer'];
  const finance = [...readers, 'finance_viewer'];
  const admin = me => me.roles.includes('admin');
  const post = (path, body) => api(path, {method: 'POST', body});
  const words = text => esc(text?.replaceAll('_', ' '));
  const time = text => text ? new Date(text).toISOString().slice(0,19).replace('T',' ') + ' UTC' : '—';
  const route = r => `${r.model} · ${r.server_label}`;
  const history = id => '/provider-routes/' + encodeURIComponent(id) + '/prices';
  const link = (id, label) => `<a href="#/prices/${encodeURIComponent(id)}">${esc(label)}</a>`;
  const stack = (top, bottom) => `<div class="cell-stack">${top}<span class="muted">${bottom}</span></div>`;
  const button = (action, label, primary = false) =>
    `<button type="button" class="btn sm ${primary ? 'primary' : ''}" data-action="${action}">${esc(label)}</button>`;
  const field = (name, label, value = '', attrs = 'required') =>
    `<div class="field"><label for="f-${name}">${esc(label)}</label>
      <input id="f-${name}" class="input" name="${name}" value="${esc(value)}" ${attrs}></div>`;
  const schedule = field('effective_at', 'Start time in UTC (optional)', '', 'type="datetime-local"');
  const utc = input => new Date(input + 'Z').toISOString();
  const start = data => data.get('effective_at') ? {effective_at:utc(data.get('effective_at'))} : {};
  const option = (name, label, selected) =>
    `<option value="${esc(name)}" ${name === selected ? 'selected' : ''}>${esc(label)}</option>`;
  const tags = {approved:'good', pending:'pending', scheduled:'scheduled', in_effect:'good',
    ok:'good', succeeded:'good', failed:'critical', failing:'critical', routes_dropped:'warning'};
  const badge = name => status(tags[name] || 'neutral', name.replaceAll('_',' '));
  const condition = rate => Object.entries(rate.condition).map(([k,v]) => words(k) + ': ' + esc(v)).join(', ');
  const unit = rate => words(rate.unit);
  const rates = (price,kinds) => price ? price.rates.map(r =>
    stack(`${words(r.kind)} · $${esc(r.rate)} ${unit(r.unit ? r : kinds.find(k => k.name === r.kind))}`, condition(r))).join('') : status('warning','No price');
  const source = s => stack(words(s.kind), [esc(s.url), s.read_at && time(s.read_at), esc(s.evidence_sha256)].filter(Boolean).join('<br>'));
  const by = price => price ? source(price.source) + stack(esc(price.set_by),
    words(price.set_by_kind) + (price.approved_by ? ' · Approved by ' + esc(price.approved_by) : '')) : '—';
  const page = (path, title, icon, roles, render) =>
    register({path, title, icon, group:'Prices and models', roles, render});

  page('models', 'Models', 'boxes', readers, async ({me}) => {
    const [models, groups, unknown, missing, kinds] = await Promise.all([
      all('/models'), all('/model-groups'), all('/unregistered-models?limit=500'), all('/unrouted-labels?limit=500'), all('/rate-kinds')
    ]);
    const editable = admin(me);
    // A model belongs to a group, so without one there is nothing to add a model to.
    const hasGroups = groups.length > 0;
    const actions = editable ? button('group','Add group',!hasGroups) + (hasGroups ? button('model','Add model',true) : '') : '';
    const unpriced = models.some(m => m.price_warnings.some(w => w.reason !== 'no_route'))
      ? '<p>' + status('warning', 'No price') + ' A route without a price is served, but its use never counts against a budget.</p>' : '';
    const html = pageHeader('Models', 'Review models, their routes and current rates in US dollars.', actions) + unpriced +
      table('Registry', ['Model / group','Status','Provider routes','Current rates', ...(editable ? ['Actions'] : [])],
        models.flatMap((m,i) => (m.routes.length ? m.routes : [null]).map(r => [
          stack(esc(m.name),esc(m.group)),
          badge(m.status) + m.price_warnings.filter(w => w.route_id === r?.id).map(w =>
            '<br>' + status('warning', w.usage_kind ? 'Missing ' + w.usage_kind : w.reason.replaceAll('_',' '))).join(''),
          r ? stack(link(r.id,r.server_label),esc(r.upstream_provider) + ' · ' + esc(r.upstream_model)) : '—',
          r ? rates(r.price) : '—',
          ...(editable ? [button('change-'+i,'Edit model') + button('route-'+i,'Add route') + (m.status === 'approved' ? '' : button('approve-'+i,'Approve',true))] : [])
        ])), hasGroups ? 'No models yet.' : 'No models yet. A model belongs to a model group, so add a group first.') +
      table('Model groups', ['Group','Description'], groups.map(g => [esc(g.name),esc(g.description)]), 'No model groups yet.') +
      table('Requested but unregistered (latest 500)', ['Model','Requests','Last seen', ...(editable ? ['Actions'] : [])],
        unknown.map((u,i) => [esc(u.model),esc(u.requests),time(u.last_seen), ...(editable ? [hasGroups ? button('register-'+i,'Register') : 'Add a group first'] : [])])) +
      table('Missing routes (latest 500)', ['Model','Server label','Last seen'], missing.map(u => [esc(u.model),esc(u.server_label),time(u.last_seen)]));
    function modelForm(name = '', model) {
      dialog(model ? 'Edit ' + name : 'Add model', (model ? '' : field('name','Model',name)) +
        `<div class="field"><label for="group">Model group</label><select class="input" name="group" id="group" required>
        ${groups.map(g => option(g.name,g.name,model?.group)).join('')}</select></div>
        <fieldset><legend>Expected usage for price warnings</legend>${kinds.map(k =>
          `<label><input type="checkbox" name="kind" value="${esc(k.name)}" ${model?.usage_kinds.includes(k.name) ? 'checked' : ''}> ${words(k.name)}</label><br>`).join('')}</fieldset>`,
        model ? 'Save model' : 'Register', async data => {
          const fields = {group:data.get('group'), usage_kinds:data.getAll('kind')};
          if (model) {
            await api('/models/' + encodeURIComponent(name),{method:'PATCH',body:{...fields,version:model.version}});
            return 'Model saved.';
          }
          await post('/models',{name:data.get('name'),...fields});
          return 'Model registered. Review its routes and prices before approval.';
        });
    }
    return {html, bind(main) {
      for (const control of main.querySelectorAll('[data-action]')) control.onclick = () => {
        const [action,i] = control.dataset.action.split('-');
        if (action === 'model') return modelForm();
        if (action === 'register') return modelForm(unknown[i].model);
        if (action === 'group') return dialog('Add group', field('name','Group name') +
          field('description','Description','',''), 'Add group', async data => {
            await post('/model-groups',Object.fromEntries(data));
          });
        const m = models[i];
        if (action === 'change') return modelForm(m.name,m);
        const path = '/models/' + encodeURIComponent(m.name);
        if (action === 'approve') return dialog('Approve ' + m.name,
          `<p>Allow requests for this model in ${esc(m.group)}?</p>`, 'Approve', async () => {
            await post(path + '/approve',{version:m.version});
            return 'Model approved.';
          });
        dialog('Add route for ' + m.name, field('server_label','Server label') +
          field('upstream_provider','Provider') + field('upstream_model','Upstream model',m.name),
          'Add route', async data => { await post(path + '/routes',Object.fromEntries(data)); });
      };
    }};
  });

  const activePrice = r => r.versions.find(v => v.standing === 'in_effect');
  const lastSaved = r => Math.max(0, ...r.versions.map(v => v.id)) || null;

  function editPrice(r, kinds, missing, propose) {
    const base = activePrice(r);
    const original = base?.rates || [];
    const editor = (i, rate = {}) => {
      const c = rate.condition || {};
      return `<fieldset data-rate><legend>Rate ${i+1}</legend>
        <div class="field"><label for="kind-${i}">Usage and unit</label>
        <select class="input" id="kind-${i}" name="kind-${i}" required>${kinds.map(k =>
          option(k.name, (k.name + ' · ' + k.unit).replaceAll('_',' '), rate.kind)).join('')}</select></div>
        ${field('amount-'+i,'US dollars',rate.rate,'inputmode="decimal" required')}
        <details ${Object.keys(c).length ? 'open' : ''}><summary>Conditions (optional)</summary>
        ${field('tier-'+i,'Service tier',c.service_tier,'')}
        ${field('tokens-'+i,'Minimum input tokens',c.min_input_tokens,'type="number" min="1"')}
        ${field('size-'+i,'Image size',c.image_size,'')}
        ${field('quality-'+i,'Image quality',c.image_quality,'')}</details>
        ${button('remove','Remove rate')}</fieldset>`;
    };
    let index = original.length;
    const extra = !index || (missing && !original.some(rate => rate.kind === missing && !condition(rate)));
    const evidence = '<div class="field"><label for="evidence">Evidence for the reviewer</label>' +
      '<textarea class="input" id="evidence" name="evidence" required></textarea></div>' +
      field('url','Pricing page URL (optional)','','type="url"') +
      field('read_at','Page read at UTC (required with URL)','','type="datetime-local"');
    const modal = dialog((propose ? 'Propose price for ' : 'Set price for ') + route(r),
      (propose ? '<p>The complete set of rates takes effect only once approved.</p>' + evidence :
        '<p>Save a complete set of rates. Leave the start blank to apply it in a few seconds. Existing future changes still apply as scheduled.</p>') +
      original.map((rate,i) => editor(i,rate)).join('') + (extra ? editor(index++,{kind:missing}) : '') +
      button('add','Add rate') + schedule, propose ? 'Submit proposal' : 'Save price', async data => {
        const values = [];
        for (let i = 0; i < index; i++) {
          if (!data.has('kind-'+i)) continue;
          const c = {};
          if (data.get('tier-'+i)) c.service_tier = data.get('tier-'+i);
          if (data.get('tokens-'+i)) c.min_input_tokens = Number(data.get('tokens-'+i));
          if (data.get('size-'+i)) c.image_size = data.get('size-'+i);
          if (data.get('quality-'+i)) c.image_quality = data.get('quality-'+i);
          values.push({kind:data.get('kind-'+i), rate:data.get('amount-'+i), condition:c});
        }
        const source = {kind:'person'};
        if (propose && (data.get('url') || data.get('read_at'))) {
          if (!data.get('url') || !data.get('read_at')) throw new Error('Give both the pricing page URL and its read time.');
          source.kind = 'pricing_page';
          source.url = data.get('url');
          source.read_at = utc(data.get('read_at'));
          const digest = await crypto.subtle.digest('SHA-256',new TextEncoder().encode(data.get('evidence')));
          source.evidence_sha256 = Array.from(new Uint8Array(digest), b => b.toString(16).padStart(2,'0')).join('');
        }
        // A scheduled price can take effect during editing without changing the
        // last saved ID. Check both, then let the server enforce based_on atomically.
        const fresh = await api(history(r.route_id));
        if (activePrice(fresh)?.id !== base?.id || lastSaved(fresh) !== lastSaved(r)) {
          throw new Error('This price changed. Reopen the editor to use the latest rates.');
        }
        const body = {based_on:lastSaved(r), rates:values, ...start(data)};
        if (propose) {
          await post('/price-proposals',{...body,route_id:r.route_id,evidence:data.get('evidence'),source});
          return 'Submitted for review. Open Price proposals to see the changes.';
        }
        const saved = await post(history(r.route_id),body);
        // Route history comes from a local catalog. Allow both instances two revision
        // checks (500 ms each) before the dialog refreshes the page.
        await new Promise(resolve => setTimeout(resolve,1000));
        return 'Price scheduled for ' + time(saved.effective_at) + '.';
      });
    const add = $('[data-action=add]',modal);
    add.onclick = () => {
      add.insertAdjacentHTML('beforebegin', editor(index++));
      $('select',add.previousElementSibling).focus();
    };
    $('form',modal).addEventListener('click', event => {
      if (event.target.dataset.action === 'remove') {
        event.target.closest('fieldset').remove();
        add.focus();
      }
    });
  }

  async function routePage(id, me, query) {
    const r = await api(history(id));
    const kinds = admin(me) ? await all('/rate-kinds') : [];
    const current = activePrice(r);
    const html = pageHeader(route(r), esc(r.upstream_provider) + ' · ' + esc(r.upstream_model),
      admin(me) ? button('propose','Propose price') + button('edit', current ? 'Edit price' : 'Add price',true) : '', '<a href="#/prices">Prices</a>') +
      table('Price history', ['Version','Status','Effective from','Rates (USD)','Source / set by'],
        r.versions.map(v => [esc(v.id),badge(v.standing),time(v.effective_at),rates(v),by(v)]));
    return {html, bind(main) {
      for (const control of main.querySelectorAll('[data-action]')) control.onclick = async () => {
        control.disabled = true;
        try {
          const fresh = await api(history(id));
          if (control.isConnected && !$('#dialog').open) {
            editPrice(fresh,kinds,query.get('kind'),control.dataset.action === 'propose');
          }
        } catch (error) {
          if (control.isConnected) notify(error.message);
        } finally { control.disabled = false; }
      };
    }};
  }

  page('prices', 'Prices', 'tag', finance, async ({me,parts,query}) => {
    if (parts.length) return routePage(parts[0],me,query);
    const at = query.get('at');
    const [routes, scheduled] = await Promise.all([
      all('/prices' + (at ? '?at=' + encodeURIComponent(utc(at)) : '')), all('/scheduled-prices')
    ]);
    const html = pageHeader('Prices', 'Select a route to see all versions. Times are UTC.') +
      `<form class="filters">${field('at','Price at UTC time',at,'type="datetime-local" required')}
        <button class="btn primary">Show prices</button><a class="btn" href="#/prices">Now</a></form>` +
      table(at ? 'Prices at ' + time(utc(at)) : 'Current prices', ['Route','Provider','Rates (USD)','Source / set by','Effective from'],
        routes.map(r => [link(r.route_id,route(r)),stack(esc(r.upstream_provider),esc(r.upstream_model)),
          rates(r.price),by(r.price),time(r.price?.effective_at)])) +
      table('Scheduled changes', ['Route','Status','Starts','Rates (USD)','Source / set by'],
        scheduled.map(v => [link(v.route_id,route(v)),badge(v.standing),time(v.effective_at),rates(v),by(v)]));
    return {html, bind(main) {
      if (!at) $('a[href="#/prices"]',main).onclick = event => {
        event.preventDefault();
        window.dashboard.refresh();
      };
      $('form',main).onsubmit = event => {
        event.preventDefault();
        location.hash = '#/prices?' + new URLSearchParams(new FormData(event.currentTarget));
      };
    }};
  });


  function canDecide(me,p) {
    return admin(me) && p.status === 'pending';
  }

  async function review(id,me) {
    const path = '/price-proposals/' + encodeURIComponent(id);
    const [p,kinds] = await Promise.all([api(path),all('/rate-kinds')]);
    const amount = value => value == null ? '—' : '$' + esc(value);
    const actions = canDecide(me,p) ? button('reject','Reject') + button('approve','Approve',true) : '';
    const html = pageHeader(route(p), badge(p.status) + ' Proposed by ' + esc(p.proposed_by) + ' (' + words(p.proposed_by_kind) + ')' + ' on ' + time(p.proposed_at),
      actions, '<a href="#/proposals">Price proposals</a>') +
      `<section class="panel catalog-evidence"><h2>Source and evidence</h2>${source(p.source)}
      <p>${esc(p.evidence || 'No additional evidence.')}</p>
      <p>Proposed start: ${p.effective_at ? time(p.effective_at) : 'After approval'}</p></section>` +
      table('Rate changes', ['Usage','Unit','Current','Proposed','Change'],p.differences.map(d => [
        stack(words(d.kind),condition(d)),unit(kinds.find(k => k.name === d.kind)),
        amount(d.current),amount(d.proposed),words(d.change)
      ]));
    return {html, bind(main) {
      for (const control of main.querySelectorAll('[data-action]')) control.onclick = () => {
        const action = control.dataset.action;
        const approving = action === 'approve';
        dialog(control.textContent + ' ' + route(p), approving ?
          '<p>Leave blank to use the proposed start.</p>' + schedule : '<p>This proposal will no longer be pending.</p>',
          control.textContent, async data => {
            if (approving && (await api(path)).current?.id !== p.current?.id) {
              throw new Error('The current price changed. Reload this proposal to compare the latest rates.');
            }
            await post(path + '/' + action,{version:p.version,...start(data)});
            return approving ? 'Proposal approved.' : 'Proposal rejected.';
          });
      };
    }};
  }

  page('proposals','Price proposals','file-pen-line',readers,async ({me,parts}) => {
    if (parts.length) return review(parts[0],me);
    const [proposals,kinds] = await Promise.all([all('/price-proposals?status=pending'),all('/rate-kinds')]);
    const actions = admin(me) ? button('import','Import built-in prices') +
      (proposals.some(p => canDecide(me,p)) ? button('bulk','Approve selected',true) : '') : '';
    const html = pageHeader('Price proposals','Open a route to compare rates and review evidence.',actions) +
      table('Pending proposals',['Route','Proposed by','Source','Proposed start','Proposed rates (USD)'],
        proposals.map((p,i) => [
          (canDecide(me,p) ? `<input type="checkbox" aria-label="Select proposal ${esc(p.id)} for ${esc(route(p))}" value="${i}"> ` : '') +
          `<a href="#/proposals/${p.id}">${esc(route(p))}</a>`,
          stack(esc(p.proposed_by) + ' (' + words(p.proposed_by_kind) + ')',time(p.proposed_at)),source(p.source),
          p.effective_at ? time(p.effective_at) : 'After approval',rates(p,kinds)
        ]));
    return {html,bind(main) {
      if (!admin(me)) return;
      $('[data-action=import]',main).onclick = () => dialog('Import built-in prices',
        '<p>Create proposals for matching unpriced routes. Prices will only change on approval.</p>', 'Import', async () => {
          const result = await post('/price-proposal-imports',{});
          return 'Created ' + result.created.length + ' proposals. Skipped ' + result.skipped.length + ' routes.';
        });
      const bulk = $('[data-action=bulk]',main);
      if (!bulk) return;
      bulk.disabled = true;
      for (const input of main.querySelectorAll('input')) {
        input.onchange = () => { bulk.disabled = !$('input:checked',main); };
      }
      bulk.onclick = () => {
        const selected = Array.from(main.querySelectorAll('input:checked'), input => proposals[input.value]);
        dialog('Approve selected proposals','<p>Leave blank to keep the proposed start times.</p>' + schedule +
          '<ul>' + selected.map(p => '<li>' + esc(route(p)) + '</li>').join('') + '</ul>', 'Approve',async data => {
            await post('/price-proposal-approvals',{proposals:selected.map(({id,version}) => ({id,version})),...start(data)});
            return 'Selected proposals approved.';
          });
      };
    }};
  });

  page('sources','Price sources','rss',finance,async ({query}) => {
    const before = query.get('before');
    const [sources,runs,routes] = await Promise.all([all('/price-sources'),
      api('/price-source-runs' + (before ? '?before=' + encodeURIComponent(before) : '')),all('/prices')]);
    const live = new Set(routes.map(r => r.route_id));
    const links = list => list.map(r => live.has(r.route_id) ? link(r.route_id,route(r)) :
      esc(route(r)) + ' (removed)').join('<br>') || '—';
    return pageHeader('Price sources','Trusted lists apply changes automatically. Review each update below.') +
      table('Trusted lists',['Source','Status','Provider routes','Last success','Last failure','Next run'],
        sources.map(s => [stack(esc(s.name),esc(s.url)),badge(s.standing),
          stack(esc(s.provider),links(routes.filter(r => r.upstream_provider === s.provider))),
          time(s.last_success_at),stack(time(s.last_failure_at),esc(s.last_error)),s.active ? time(s.next_run_at) : '—'])) +
      table('Update history',['Source','Started','Status','Changes applied','Not mapped','Dropped'],
        runs.items.map(r => [esc(r.source),time(r.started_at),stack(badge(r.status),esc(r.error)),
          r.changed.map(c => link(c.route_id,route(c) + ' · version ' + c.price_version_id)).join('<br>') || '—',
          links(r.not_mapped),links(r.dropped)])) +
      (runs.next_before ? `<a class="btn" href="#/sources?before=${runs.next_before}">Older runs</a>` : '');
  });

  page('unpriced','Unpriced usage','circle-dollar-sign',readers,async ({me,query}) => {
    const cursor = query.get('cursor');
    const [entries,routes,calendar] = await Promise.all([
      api('/unpriced-usage' + (cursor ? '?cursor=' + encodeURIComponent(cursor) : '')),
      all('/prices'), all('/spending/months')
    ]);
    const live = new Map(routes.map(r => [r.route_id,r]));
    const action = (id,kind) => live.has(id) ?
      `<a href="#/prices/${id}?kind=${encodeURIComponent(kind)}">${admin(me) ? 'Set price' : 'View price'}</a>` :
      '<a href="#/models">Check routes</a>';
    const month = calendar.find(m => m.from === query.get('from')) || calendar[0];
    const params = new URLSearchParams({period:'month',by:'model,route',usage:true,from:month.from,limit:500});
    if (month.to) params.set('to',month.to);
    const totals = await all('/spending?' + params);
    const html = pageHeader('Unpriced usage','Add missing rates for future requests. Earlier records stay unpriced.') +
      table('Recent events',['Route','Usage','Quantity','Reason','Recorded','Action'],
        entries.items.map(e => [
          stack(esc(e.model || 'Unknown model'),esc(e.server_label)),words(e.usage_kind),esc(e.quantity),
          words(e.reason),time(e.recorded_at),action(e.route_id,e.usage_kind)
        ])) +
      (entries.next_cursor ? `<a class="btn" href="#/unpriced?cursor=${encodeURIComponent(entries.next_cursor)}">Older events</a>` : '') +
      `<div class="field section-gap"><label for="month">Month for usage totals</label><select id="month" class="input">
      ${calendar.map(m => option(m.from,m.from.slice(0,7),month.from)).join('')}</select></div>` +
      table('Unpriced quantities by month',['Month','Route','Usage','Quantity','Action'],
        totals.flatMap(row => Object.entries(row.unpriced).map(([kind,quantity]) => [
          esc(row.period_start.slice(0,7)),stack(esc(row.model),esc(live.get(row.route)?.server_label || row.route)),
          words(kind),esc(quantity),action(row.route,kind)
        ])));
    return {html,bind(main) {
      $('#month',main).onchange = event => {
        location.hash = '#/unpriced?from=' + encodeURIComponent(event.target.value);
      };
    }};
  });
})();
