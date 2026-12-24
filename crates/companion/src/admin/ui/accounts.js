(() => {
  "use strict";
  const {register, api, all, $, pageHeader, hbars, esc, money, count, table, meterFluid, status, dialog, notify, teamLabel, checkTeamName, keyStops, keyState, keyWords} = window.dashboard;
  const keys = window.keys;
  const read = ['admin','viewer','team_lead'];
  const spending = [...read, 'finance_viewer'];
  const full = me => me.roles.some(role => ['admin','viewer'].includes(role));
  const canWrite = me => me.roles.includes('admin');
  const lead = me => !full(me) && me.roles.includes('team_lead');
  const owners = ['user','team','organization'];
  const dimensions = [...owners, 'model','route','group'];
  const encode = encodeURIComponent;
  const date = value => `<time>${esc(value?.replace('T',' '))}</time>`;
  const amount = value => value == null ? '—' : '<span class="num">' + money(value, Math.max(2,String(value).split('.')[1]?.length || 0)) + '</span>';
  const percent = b => +b.limit ? 100 * b.spent / b.limit : 100;
  const used = b => `${meterFluid(percent(b))} ${percent(b).toFixed(1)}%${b.used_up ? ' ' + status('critical','Used up') : percent(b)>=80 ? ' '+status('warning','Near limit') : ''}`;
  const title = text => text[0].toUpperCase()+text.slice(1);
  const field = (name,label,attributes='') => `<label class="field">${esc(label)}<input name="${name}" class="input" required ${attributes}></label>`;
  // What a spending category is called: a user is a person or an API key.
  const category = name => name==='user' ? 'Individual' : title(name);
  const select = (name,label,values,current,text=title) => `<label class="field">${esc(label)}<select name="${name}" class="input">${values.map(v=>`<option value="${esc(v)}" ${current===v?'selected':''}>${esc(text(v))}</option>`).join('')}</select></label>`;
  const link = (target,text) => `<a href="#/${esc(target)}">${esc(text)}</a>`;
  const person = (owner,id) => link('people/'+owner+'/'+encode(id),owner==='team'?teamLabel(id):id);
  const teamCell = team => team==null ? teamLabel(null) : person('team',team);
  const reset = b => b.resets_at ? date(b.resets_at) : '—';
  const period = b => b.length ? b.length+' from '+b.start : b.period;
  const reportPath = params => '/spending?' + new URLSearchParams(params);

  function requests(items) {
    return table('Recent requests',['Started','User','Model or tool','Result','Decision','Cost'],items.map(r=>[
      date(r.started_at),esc(r.user||'—'),esc(r.model||r.last_decision?.tool||'—'),
      r.outcome==='refused' ? status('critical','Refused') : status('good','Allowed'),
      esc(r.last_decision?.reason || r.gateway?.reason), amount(r.cost)
    ]));
  }

  // The state of each key, by id, for a list that names keys. Only admins and viewers read keys; a
  // team lead's members carry the state of those in their teams.
  const allKeys = async () => new Map((await all('/keys?limit=500')).map(key=>[key.id,key]));
  const memberKeys = list => new Map(list.filter(m=>m.key).map(m=>[m.id,m.key]));
  async function keysListed(me) {
    if (full(me)) return allKeys();
    return lead(me) ? memberKeys(await members(me.teams)) : new Map();
  }
  const withState = (html,id,states) => states?.has(id) ? html+' '+keyState(states.get(id)) : html;

  // What a new deployment still needs before a key can be used. It is read from the records each
  // time, so nothing about it is stored and it goes away once everything is done.
  async function checklist(me,registry) {
    if (!canWrite(me)) return '';
    const [models,keys] = await Promise.all([registry, all('/keys?limit=500')]);
    const approved = models.filter(m=>m.status==='approved');
    const steps = [
      [approved.length>0, 'models', 'Approve a model',
        'Add a model group and a model, then approve it.'],
      [approved.length>0 && approved.every(m=>!m.price_warnings.length), 'models', 'Add prices',
        'Give each approved model a route and a price. A route without a price is still served, but its use never counts against a budget.'],
      [keys.some(k=>!keyStops(k).length && (k.model_access||k.tool_access)), 'people', 'Create an API key',
        'Make a key that may use models or MCP tools, for an application or a person.'],
    ];
    if (steps.every(([done])=>done)) return '';
    return `<section class="panel section-gap" aria-label="Get started"><div class="panel-head"><h2>Get started</h2></div>
      <ol>${steps.map(([done,path,name,help])=>
        `<li>${link(path,name)} ${done?status('good','Done'):status('pending','To do')}<br><span class="muted">${help}</span></li>`).join('')}</ol></section>`;
  }

  async function attention(me,registry) {
    const alerts = [];
    const item = (active,path,label) => { if (active) alerts.push(`<li>${link(path,label)}</li>`); };
    if (me.roles.some(r=>read.includes(r))) {
      const budgets = await all('/budgets?limit=500');
      const near = budgets.filter(b=>percent(b)>=80);
      item(near.length,'budgets',`Budgets at or above 80% (${near.length})`);
    }
    if (full(me)) {
      const [models,health,prices,tools,usage] = await Promise.all([
        registry, api('/health'), api('/price-proposals?status=pending&limit=1'),
        api('/tool-reviews?limit=1'),api('/unpriced-usage?limit=1')
      ]);
      item(usage.items.length,'unpriced','Unpriced usage');
      item(models.some(m=>m.price_warnings.length),'models',
        'Missing routes or prices (unpriced use never counts against a budget)');
      item(models.some(m=>m.status==='pending'),'models','Models awaiting approval');
      item(prices.items.length,'proposals','Pending price proposals');
      item(tools.items.length,'reviews','Pending tool reviews');
      item(health.price_sources.some(s=>s.standing==='failing'),'sources','Failing price sources');
      item(health.instances.some(i=>i.reconciliation?.alert),'health','Usage report discrepancy');
    }
    return me.roles.some(r=>read.includes(r)) ? `<section class="panel section-gap"><div class="panel-head"><h2>Needs attention</h2></div>${alerts.length ? '<ul>'+alerts.join('')+'</ul>' : '<p>No outstanding items.</p>'}</section>` : '';
  }

  function certificate(cost,requests,models,label) {
    const figure = (name,value,note) => `<div><p class="figure-label">${name}</p><p class="figure ${value.length>10?'sm':'md'}">${value}</p><p class="figure-note">${note}</p></div>`;
    return `<section class="certificate" aria-label="Spending summary">
      ${figure('Spent this month',money(cost),'Through the latest usage report')}
      ${figure('Requests',count(requests),'With recorded usage this month')}
      ${figure('Models',count(models),label)}
    </section>`;
  }

  register({path:'overview', title:'Overview', icon:'layout-dashboard', group:'Spending', roles:spending,
    async render({me,query}) {
      const teams = me.teams || [];
      const team = query.get('team') || (lead(me) ? teams[0] : null);
      if (team && !teams.includes(team)) throw new Error('Your roles do not allow this team.');
      const by = team || lead(me) ? 'user' : 'team';
      const filter = team ? {team} : {};
      const selector = teams.length ? `<label class="field">Team<select class="input" id="overview-team">
        ${full(me)?'<option value="">All teams</option>':''}
        ${teams.map(t=>`<option ${t===team?'selected':''} value="${esc(t)}">${esc(teamLabel(t))}</option>`).join('')}
      </select></label>` : '';
      const registry = full(me) ? all('/models?limit=500') : null;
      const [people,models,alerts,steps,states] = await Promise.all([
        ...[by,'model'].map(d=>all(reportPath({period:'month',by:d,...filter,limit:500}))),
        attention(me,registry), checklist(me,registry),
        by==='user' ? keysListed(me) : null
      ]);
      function panel(items,dimension) {
        const name = r => dimension==='team' ? teamLabel(r.team) : r[dimension] || 'Unknown';
        const state = r => dimension==='user' && states.has(r.user) ? ' · key '+keyWords(states.get(r.user)).toLowerCase() : '';
        const rows = items.map(r=>({name:name(r),value:+r.cost, sub:count(r.requests)+(r.requests===1?' request':' requests')+state(r)}))
          .sort((a,b)=>b.value-a.value).slice(0,8);
        return `<section class="panel"><div class="panel-head"><h2>Spending by ${dimension==='user'?'member':dimension}</h2><span class="end">${link('spending?'+new URLSearchParams({by:dimension,...filter}),dimension==='user'?'All individuals':'All '+dimension+'s')}</span></div>${rows.length?hbars(rows):'<p>No spending yet.</p>'}</section>`;
      }
      const html = pageHeader('Overview','This month so far',selector) +
        certificate(models.reduce((sum,m)=>sum+Number(m.cost),0),
          models.reduce((n,m)=>n+m.requests,0),models.filter(m=>m.model).length,'Used this month') + steps +
        `<div class="grid cols-2 section-gap">${panel(people,by)}${panel(models,'model')}</div>` + alerts;
      return {html,bind(root) {
        const picker = $('#overview-team',root);
        if (picker) picker.onchange = ()=>{ location.hash = '/overview?team='+encode(picker.value); };
      }};
    }});

  async function charged(query) {
    const page = await api('/spending/requests?' + query);
    const next = new URLSearchParams(query);
    next.set('before',page.next_before);
    return pageHeader('Charged requests',`${date(query.get('from'))} to ${date(query.get('to'))} (exclusive)`) +
      table('Usage behind this figure',['Started','Individual','Team','Model','Request','Cost'],
        page.items.map(r=>[date(r.started_at),esc(r.user),esc(teamLabel(r.team)),esc(r.model),esc(r.request_id),amount(r.cost)])) +
      (page.next_before ? link('spending/requests?'+next,'Older requests') : '');
  }

  register({path:'spending',title:'Spending',icon:'chart-column',group:'Spending',roles:spending,
    async render({me,query,parts}) {
      if (parts[0]==='requests') return charged(query);
      const calendar = await api('/spending/months');
      const months = calendar.items.map(m=>m.from.slice(0,7));
      const month = query.get('month') || months[0];
      const range = calendar.items[months.indexOf(month)];
      if (!range) throw new Error('This month is outside the retained history. Open Spending to choose another.');
      const by = query.get('by') || 'team';
      if (!dimensions.includes(by)) throw new Error('Unknown spending category.');
      const period = query.get('period') || 'month';
      const params = {by,period,from:range.from};
      if (range.to) params.to = range.to;
      const filters = dimensions.filter(d=>query.has(d));
      for (const d of filters) params[d] = query.get(d);
      // Finer intervals may cover only the retained part of the selected month.
      // Use the measured bounds for the label, continuation pages and CSV alike.
      const page = {...params,limit:100};
      if (query.has('after')) {
        page.after = query.get('after');
        page.from = query.get('from');
        page.to = query.get('to');
      }
      const [first,states] = await Promise.all([api(reportPath(page)), by==='user' ? keysListed(me) : null]);
      const named = (dimension,value) => dimension==='team' ? esc(teamLabel(value)) : esc(value??'Unknown');
      // A finance viewer reads everyone's spending but has no page for them, and a team lead who is
      // also one could not open the page of someone outside their teams.
      const linked = full(me) || (lead(me) && !me.roles.includes('finance_viewer'));
      const individualName = id => linked ? person('user',id) : esc(id);
      const rowName = r => by==='user' && r.user!=null ? withState(individualName(r.user),r.user,states) : named(by,r[by]);
      params.from = first.from;
      params.to = first.to;
      const next = new URLSearchParams({...params,month,after:first.next_after});
      const csv = values => '/api/v1/spending/export?'+esc(new URLSearchParams(values));
      const controls = `<form class="filters" id="report">
        ${select('month','Month',months,month)}${select('period','Intervals',['month','week','day','hour'],period)}
        ${select('by','Group by',dimensions,by,category)}
        <button class="btn primary">Apply</button>${link('spending','Clear filters')}</form>`;
      const drill = r => {
        if (!r.period_end) return 'Unavailable';
        const from = Date.parse(first.from)>Date.parse(r.period_start)?first.from:r.period_start;
        const to = Date.parse(first.to)<Date.parse(r.period_end)?first.to:r.period_end;
        if (Date.parse(to)<=Date.parse(first.detail_from)) return 'Details expired';
        const partial = Date.parse(from)<Date.parse(first.detail_from);
        const selected = new URLSearchParams({from:partial?first.detail_from:from,to});
        for (const d of filters) selected.set(d,params[d]);
        if (r[by]==null) selected.set('missing',by);
        else selected.set(by,r[by]);
        return link('spending/requests?'+selected,partial?'Retained requests':'Requests');
      };
      const html = pageHeader('Spending',`${date(first.from)} to ${date(first.to)} (exclusive) · ${esc(calendar.time_zone)}`,
        `<a class="btn" download href="${csv(params)}">Export CSV</a>` +
        (first.next_after || page.after ? `<a class="btn" download href="${csv({...page,...params})}">Export page</a>` : '')) +
        controls + filters.map(d=>`<p>${category(d)} · ${named(d,params[d])}</p>`).join('') +
        `<p>Report total · ${amount(first.totals.cost)} · ${count(first.totals.requests)} requests</p>` +
        table('Spending by '+category(by).toLowerCase(),['Period start',category(by),'Requests','Cost','Details'],
          first.items.map(r=>[date(r.period_start),rowName(r),count(r.requests),amount(r.cost),drill(r)])) +
        (first.next_after ? link('spending?'+next,'Next page') : '');
      return {html, bind(root) {
        $('#report',root).onsubmit = event=>{
          event.preventDefault();
          for (const key of ['after','from','to']) query.delete(key);
          for (const [key,value] of new FormData(event.currentTarget)) query.set(key,value);
          location.hash = '/spending?'+query;
        };
      }};
    }});

  function budgetTable(items, editable, defaults=false, states=null) {
    const name = defaults ? 'Default budgets' : 'Current budgets';
    const columns = defaults ? ['Owner','Period','Limit'] :
      ['Owner','Period','Limit','Spent','Left','Used','Resets'];
    if (editable) columns.push('Actions');
    return table(name,columns,items.map((b,i)=>{
      // Only an individual can be a key: an organization may have the same id as one.
      const owner = () => b.owner==='team' ? esc(teamLabel(b.owner_id))
        : b.owner==='user' ? withState(esc(b.owner_id),b.owner_id,states) : esc(b.owner_id);
      const row = [defaults ? title(b.owner) : `${title(b.owner)} · ${owner()} <span class="muted">#${esc(b.id)}</span>`,esc(period(b)),amount(b.limit)];
      if (!defaults) row.push(amount(b.spent),amount(b.remaining),used(b),reset(b));
      if (editable) row.push(`<button class="btn sm" data-edit="${i}">Edit</button> <button class="btn sm danger" data-remove="${i}">Remove</button>`);
      return row;
    }));
  }

  // `holder` is the key or person a new budget is for, when its page already says who.
  function addBudget(defaults, holder) {
    const target = defaults ? 'default budget' : 'budget';
    const form = dialog('New '+target+(holder ? ' for '+holder : ''),(holder ? '' : select('owner','Owner',owners) +
      (defaults ? '' : field('id','Owner ID'))) +
      select('period','Period',['hour','day','week','month','custom'],'month') +
      `<div id="custom" hidden>${field('length','Duration (for example 6h)')}${field('start','First start with time zone offset')}</div>` +
      field('limit','Limit in dollars','inputmode="decimal"'), 'Create', async data=>{
        const body = {...Object.fromEntries(data), ...(holder ? {owner:'user',id:holder} : {})};
        if (!defaults && body.owner==='team') checkTeamName(body.id);
        await api(defaults?'/default-budgets':'/budgets',{method:'POST',body});
        return 'Created '+target+'.';
      });
    const unit = $('select[name=period]', form);
    unit.onchange = ()=>{
      const area = $('#custom', form);
      area.hidden = unit.value!=='custom';
      for (const input of area.querySelectorAll('input')) input.disabled=area.hidden;
    };
    unit.onchange();
  }

  function changeBudget(b,defaults,remove) {
    const action = remove ? 'Remove' : 'Edit';
    const what = defaults ? 'default budget' : 'budget';
    const path = (defaults ? '/default-budgets/' : '/budgets/') + b.id;
    // A default budget is for owners yet to come, so it names none.
    const whom = defaults ? 'Every new '+b.owner
      : title(b.owner)+' '+(b.owner==='team' ? teamLabel(b.owner_id) : b.owner_id);
    dialog(action+' '+what,`<p>${esc(whom)} · ${esc(period(b))} · ${amount(b.limit)}</p>` +
      (remove ? '<p>This limit will no longer apply.</p>' :
        field('limit','Limit in dollars',`value="${esc(b.limit)}" inputmode="decimal"`)),
      remove?'Remove':'Save',async data=>{
        if (remove) await api(path+'?version='+b.version,{method:'DELETE'});
        else await api(path,{method:'PATCH',body:{version:b.version,limit:data.get('limit')}});
        return remove?'Budget removed.':'Budget updated.';
      });
  }

  // An id with `key:` that is not an API key is one an earlier release recorded.
  const kind = m => m.key ? 'API key' : m.id.startsWith('key:') ? 'Key of an earlier release' : 'Person';
  function memberTable(members) {
    return table('Team members',['Member','Type','Team','Key state','Own budget'],members.map(m=>[
      person('user',m.id),kind(m),person('team',m.team),m.key ? keyState(m.key) : '—',
      m.near_limit ? status('warning','Near or at a limit') : 'No warnings'
    ]),'No members yet. A person is listed after their first request, and an API key as soon as it is in the team.');
  }
  async function members(teams) {
    return (await Promise.all(teams.map(async team=>
      (await all('/team-members?team='+encode(team)+'&limit=500')).map(m=>({...m,team}))))).flat();
  }

  register({path:'budgets',title:'Budgets',icon:'wallet',group:'Spending',roles:read,
    async render({me}) {
      const editable = canWrite(me);
      const [items,defaults,team,states] = await Promise.all([
        all('/budgets?limit=500'),full(me)?all('/default-budgets'):[],lead(me)?members(me.teams):[],
        full(me)?allKeys():null
      ]);
      items.sort((a,b)=>percent(b)-percent(a));
      const actions = (full(me)?'<a class="btn" download href="/api/v1/export">Export JSON</a>':'')+
        (editable?'<button class="btn" id="import">Import</button><button class="btn" id="new-default">New default</button><button class="btn primary" id="new-budget">New budget</button>':'');
      const html = pageHeader('Budgets','Closest to the limit first. Warnings begin at 80%.',actions)+
        `<div class="filters" id="budget-filter"><label class="field">Owner ID<input class="input" type="search"></label>
          ${select('owner','Owner',['all',...owners])}${select('period','Period',['all','hour','day','week','month','custom'])}
          ${select('usage','Usage',['all','near limit','used up'])}</div>` +
        budgetTable(items,editable,false,states) + (full(me)?budgetTable(defaults,editable,true):memberTable(team));
      return {html,bind(root) {
        const filters = $('#budget-filter',root);
        filters.oninput = ()=>{
          const term = $('input',filters).value.toLowerCase();
          const [owner,unit,usage] = [...filters.querySelectorAll('select')].map(s=>s.value);
          const panel = $('[aria-label="Current budgets"]',root);
          let shown = 0;
          panel.querySelectorAll('tbody tr').forEach((row,i)=>{
            const b = items[i];
            row.hidden = !b.owner_id.toLowerCase().includes(term) ||
              (owner!=='all' && owner!==b.owner) || (unit!=='all' && unit!==b.period) ||
              (usage==='used up' && !b.used_up) || (usage==='near limit' && percent(b)<80);
            if (!row.hidden) shown++;
          });
          $('.sub',panel).textContent = count(shown)+' of '+count(items.length);
        };
        if (!editable) return;
        $('#new-budget',root).onclick = ()=>addBudget(false);
        $('#new-default',root).onclick = ()=>addBudget(true);
        $('#import',root).onclick = ()=>dialog('Import budgets',
          '<p>Matching limits will be updated. Included defaults will replace existing defaults.</p>'+
          field('file','Budget file','type="file" accept=".json"'),'Import', async data=>{
            const body = JSON.parse(await data.get('file').text());
            await api('/import',{method:'POST',body});
            return 'Budgets imported.';
          });
        for (const btn of root.querySelectorAll('[data-edit],[data-remove]')) {
          const isDefault = !!btn.closest('[aria-label="Default budgets"]');
          const entry = (isDefault?defaults:items)[btn.dataset.edit??btn.dataset.remove];
          btn.onclick = ()=>changeBudget(entry,isDefault,btn.dataset.remove!==undefined);
        }
      }};
    }});

  const resource = owner => '/'+owner+'s';
  const section = (heading,body,end='') => `<section class="panel section-gap" aria-label="${esc(heading)}">
    <div class="panel-head"><h2>${esc(heading)}</h2>${end?`<span class="end">${end}</span>`:''}</div>${body}</section>`;
  const facts = pairs => `<dl class="facts">${pairs.map(([name,value])=>`<dt>${esc(name)}</dt><dd>${value}</dd>`).join('')}</dl>`;
  const reach = key => [key.model_access&&'Models',key.tool_access&&'MCP tools'].filter(Boolean).join(', ') || 'Nothing';
  const adminAccess = key => key.dashboard_role ? 'Dashboard role: '+esc(keys.words(key.dashboard_role)) :
    key.permission_sets.length ? 'Permissions: '+esc(key.permission_sets.map(keys.words).join(', ')) : 'None';
  const expiry = key => key.expires_at ? date(key.expires_at) : 'Never';

  function keyFacts(key) {
    const earlier = key.replaced_secrets.map(s=>`ends in ${esc(s.hint)}, stops at ${date(s.ends_at)}`);
    return section('Key',facts([
      ['Team',teamCell(key.team)],
      ['Organization',key.organization ? person('organization',key.organization) : 'None'],
      ['May reach',reach(key)],
      ['Admin access',adminAccess(key)],
      ['Roles for access policies',esc(key.roles.join(', ') || 'None')],
      ['Expires',expiry(key)],
      ['Secret',key.hint ? 'ends in '+esc(key.hint) : 'None'],
      ...(earlier.length ? [['Replaced secrets',earlier.join('<br>')]] : []),
      ['Created',date(key.created_at)],
      ...(key.revoked_at ? [['Revoked',date(key.revoked_at)]] : [])
    ]));
  }

  // The team and where it comes from, for an individual whose record this page cannot change.
  // `team` is undefined when nothing the viewer can read says it.
  // A team lead sees only requests made in their own teams, so what they show of a person's team
  // may be out of date.
  function teamAndRole(id,team,scoped) {
    const value = team===undefined ? 'Not known until their next request' : teamCell(team);
    if (keys.name(id)) return section('API key',facts([['Team',value]]));
    if (id.startsWith('key:')) return section('Team and role',facts([['Team',value]]) +
      '<p>An earlier release recorded this key from the gateway’s configuration. It no longer works.</p>');
    return section('Team and role',facts([[scoped ? 'Team in their latest request you can see' : 'Team',value]]) +
      '<p>Their team and role come from the identity provider. Change them there; they cannot be changed here.</p>');
  }

  function budgetPanel(heading,budgets,editable,add='') {
    const rows = budgets.map((b,i)=>`<div class="meter-row">
      <span class="who">${esc(title(period(b)))} · ${amount(b.spent)} of ${amount(b.limit)}</span>
      <span class="vals">${percent(b).toFixed(1)}%${b.used_up ? ' '+status('critical','Used up') : percent(b)>=80 ? ' '+status('warning','Near limit') : ''}</span>
      ${meterFluid(percent(b))}
      <span class="muted">${b.resets_at ? 'Resets '+date(b.resets_at) : ''}</span>
      <span class="vals">${editable ? `<button class="btn sm" data-edit="${i}" aria-label="Edit ${esc(period(b))} budget">Edit</button>
        <button class="btn sm danger" data-remove="${i}" aria-label="Remove ${esc(period(b))} budget">Remove</button>` : ''}</span></div>`);
    return section(heading,rows.join('') || '<p>No budget.</p>',add);
  }

  // A person's or an API key's page: their own budgets and spending, and their team's budget beside.
  async function individual(me,id) {
    const path = '/users/'+encode(id);
    const filter = new URLSearchParams({user:id});
    const keyName = keys.name(id);
    // A team lead reads neither a member's own budgets nor the keys themselves.
    const [record,key,budgets,report,recent,member] = await Promise.all([
      full(me) ? api(path) : null,
      full(me) && keyName ? api('/keys/'+encode(keyName)) : null,
      lead(me) ? [] : all('/budgets?owner=user&owner_id='+encode(id)),
      api(reportPath({user:id,period:'month'})),
      api('/requests?'+filter),
      // Only a key's team and state come from the list of members.
      lead(me) && keyName ? members(me.teams).then(list=>list.find(m=>m.id===id)) : null
    ]);
    // A key's team is stored. A person's comes with each request, from the identity provider.
    const team = key ? key.team : keyName ? member?.team : recent.items.length ? recent.items[0].team : undefined;
    const teamBudgets = team ? await all('/budgets?owner=team&owner_id='+encode(team)) : [];
    const state = key || member?.key;
    const changeable = canWrite(me) && !key?.revoked_at;
    const ownKey = !!key && changeable;
    const block = !record?.blocked;
    const action = block ? 'Block' : 'Unblock';
    const button = (label,name,style='') => `<button class="btn ${style}" data-key="${name}">${label}</button>`;
    const actions = (ownKey ? button('Move','move')+button('Change access','access')+button('Replace secret','replace') : '') +
      (changeable ? `<button id="block" class="btn ${block?'danger':''}">${action}</button>` : '') +
      (ownKey ? button('Revoke','revoke','danger') : '');
    const type = keyName ? 'API key' : id.startsWith('key:') ? 'Key of an earlier release' : 'Person';
    const own = lead(me) ? '' : budgetPanel(keyName?'Budgets of this key':'Budgets of this person',budgets,ownKey,
      ownKey ? '<button class="btn sm" id="add-budget">New budget</button>' : '');
    const shared = team ? budgetPanel('Budgets of the team '+teamLabel(team),teamBudgets,false,person('team',team)) : '';
    const html = pageHeader(id,
      `${type} · ${amount(report.totals.cost)} this month · ${link('spending?'+new URLSearchParams({by:'model',user:id}),'Spending by model')} · ${link('people','People and teams')}`,
      actions) +
      `<p class="states">${state ? keyState(state) : record?.blocked ? status('critical','Blocked') : ''}</p>` +
      (key?.dashboard_role==='admin' ? keys.fullAdmin : '') +
      (key ? keyFacts(key) : teamAndRole(id,team,lead(me))) +
      (own && shared ? `<div class="grid cols-2">${own}${shared}</div>` : own+shared) +
      requests(recent.items);
    return {html,bind(root) {
      if (changeable) $('#block',root).onclick = ()=>dialog(action+' '+(keyName?'key':'user'),
        `<p>${esc(id)}</p><p>${block?'The next request will be refused.':'Policy and budget checks will still apply.'}</p>`,
        action, async ()=>{
          await api(path+'/'+action.toLowerCase(),{method:'POST',body:{version:record.version}});
          return action+'ed '+id+'.';
        });
      if (!ownKey) return;
      for (const control of root.querySelectorAll('[data-key]'))
        control.onclick = async ()=>{
          try { await keys[control.dataset.key](key); }
          catch (error) { notify(error.message); }
        };
      $('#add-budget',root).onclick = ()=>addBudget(false,id);
      for (const control of root.querySelectorAll('[data-edit],[data-remove]'))
        control.onclick = ()=>changeBudget(budgets[control.dataset.edit??control.dataset.remove],false,control.dataset.remove!==undefined);
    }};
  }

  // A team's or an organization's page.
  async function group(me,owner,id) {
    if (lead(me) && owner==='organization') throw new Error('Your roles do not allow this page.');
    const path = resource(owner)+'/'+encode(id);
    const filter = new URLSearchParams({[owner]:id});
    const [record,budgets,report,recent,team] = await Promise.all([
      full(me)?api(path):null,
      all('/budgets?owner='+owner+'&owner_id='+encode(id)),
      api(reportPath({[owner]:id,period:'month'})),
      owner==='organization'?api('/spending/requests?'+filter):api('/requests?'+filter),
      owner==='team'?members([id]):[]
    ]);
    const block = !record?.blocked;
    const action = block?'Block':'Unblock';
    const editable = canWrite(me)&&owner==='team';
    const name = owner==='team' ? teamLabel(id) : id;
    const html = pageHeader(name,`${title(owner)} · ${amount(report.totals.cost)} this month · ${link('people','People and teams')}`,
      editable ? `<button id="block" class="btn ${block?'danger':''}">${action}</button>`:'') +
      (record?.blocked ? status('critical','Blocked'):'')+
      budgetTable(budgets,false)+
      (owner==='team'?memberTable(team):'')+
      (owner==='organization'? table('Recent charges',['Started','User','Model','Cost'],recent.items.map(r=>[date(r.started_at),esc(r.user),esc(r.model),amount(r.cost)])):requests(recent.items));
    return {html,bind(root) {
      if (!editable) return;
      $('#block',root).onclick = ()=>dialog(action+' '+owner,
        `<p>${esc(name)}</p><p>${block?'The next request will be refused.':'Policy and budget checks will still apply.'}</p>`,
        action, async ()=>{
          await api(path+'/'+action.toLowerCase(),{method:'POST',body:{version:record.version}});
          return action+'ed '+name+'.';
        });
    }};
  }

  function newTeam() {
    const modal = dialog('New team',field('id','Team name') +
      '<p class="hint">It gets the default budgets of a team. People join it through the identity provider; keys are moved into it here.</p>',
      'Create team', async data=>{
        const form = $('form',modal);
        const id = data.get('id');
        checkTeamName(id);
        await api('/teams',{method:'POST',body:{id}});
        const message = 'Created the team '+teamLabel(id)+'.';
        // Going to the team's page closes any open form, so not one opened since this one.
        if (form.isConnected || !$('#dialog').open) location.hash = '/people/team/'+encode(id);
        else notify(message);
        return message;
      });
  }

  register({path:'people',title:'People and teams',icon:'users',group:'Spending',roles:read,
    async render({me,parts}) {
      if (parts.length===2) {
        const [owner,id] = parts;
        if (owner==='key') return individual(me,'key:'+id);
        if (!owners.includes(owner)) throw new Error('Your roles do not allow this page.');
        return owner==='user' ? individual(me,id) : group(me,owner,id);
      }
      const about = 'People, API keys and teams. Choose one to see its budgets, spending and recent activity.';
      if (lead(me)) return pageHeader('People and teams',about)+
        table('Teams',['Team'],me.teams.map(id=>[person('team',id)]))+memberTable(await members(me.teams));
      const [apiKeys,...groups] = await Promise.all([all('/keys?limit=500'),
        ...owners.map(owner=>all(resource(owner)+'?limit=500'))]);
      // A key is listed with the keys, where its state is, and not again with the users.
      const managed = new Set(apiKeys.map(key=>key.id));
      const [users,teams,organizations] = groups;
      const access = r => r.blocked ? status('critical','Blocked') : status('good','Active');
      const html = pageHeader('People and teams',about,
        canWrite(me) ? '<button class="btn" id="new-team">New team</button><button class="btn primary" id="new-key">New API key</button>' : '') +
        table('API keys',['Key','Team','State','May reach','Admin access','Expires'],apiKeys.map(key=>[
          link('people/key/'+encode(key.name),key.id),teamCell(key.team),keyState(key),reach(key),adminAccess(key),expiry(key)
        ]),'No API keys yet.') +
        table('Users',['User','Created','Access'],users.filter(r=>!managed.has(r.id)).map(r=>[person('user',r.id),date(r.created_at),access(r)])) +
        table('Teams',['Team','Created','Access'],teams.map(r=>[person('team',r.id),date(r.created_at),access(r)])) +
        table('Organizations',['Organization','Created'],organizations.map(r=>[person('organization',r.id),date(r.created_at)]));
      return {html,bind(root) {
        if (!canWrite(me)) return;
        $('#new-team',root).onclick = newTeam;
        $('#new-key',root).onclick = ()=>keys.create().catch(error=>notify(error.message));
      }};
    }});

  function prices(routes) {
    return routes.map(route=>`<p>${esc(route.server_label)}</p>` + route.rates.map(rate=>{
      const conditions = Object.entries(rate.condition||{}).map(([k,v])=>k+' '+JSON.stringify(v)).join(', ');
      return esc([rate.kind,'$'+rate.rate,rate.unit,conditions].join(' ').replaceAll('_',' '));
    }).join('<br>')).join('') || 'No current price';
  }

  register({path:'usage',title:'My usage',icon:'user-round',group:'Account',roles:['admin','viewer','developer'],
    async render() {
      const [report,budgets,recent,models] = await Promise.all([
        api('/my/spending?period=month'),all('/my/budgets'),api('/my/requests'),api('/my/models')
      ]);
      return pageHeader('My usage','This month so far',
        `<a class="btn" download href="/api/v1/my/spending/export?${esc(new URLSearchParams({period:'month',by:'model',from:report.from,to:report.to}))}">Export CSV</a>`) +
        certificate(report.totals.cost,report.totals.requests,models.data.length,'Available to you now') +
        budgetTable(budgets,false) + requests(recent.items) +
        table('Available models',['Model','Group','Current prices'],models.data.map(m=>[esc(m.id),esc(m.owned_by),prices(m.prices)]));
    }});
})();
