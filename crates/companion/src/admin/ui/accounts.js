(() => {
  "use strict";
  const {register, api, all, $, pageHeader, hbars, esc, money, count, table, meterFluid, status, dialog} = window.dashboard;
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
  const select = (name,label,values,current) => `<label class="field">${esc(label)}<select name="${name}" class="input">${values.map(v=>`<option value="${esc(v)}" ${current===v?'selected':''}>${esc(title(v))}</option>`).join('')}</select></label>`;
  const link = (target,text) => `<a href="#/${esc(target)}">${esc(text)}</a>`;
  const person = (owner,id) => link('people/'+owner+'/'+encode(id),id);
  const reset = b => b.resets_at ? date(b.resets_at) : '—';
  const period = b => b.length || b.period;
  const reportPath = params => '/spending?' + new URLSearchParams(params);

  function requests(items) {
    return table('Recent requests',['Started','User','Model or tool','Result','Decision','Cost'],items.map(r=>[
      date(r.started_at),esc(r.user||'—'),esc(r.model||r.last_decision?.tool||'—'),
      r.outcome==='refused' ? status('critical','Refused') : status('good','Allowed'),
      esc(r.last_decision?.reason || r.gateway?.reason), amount(r.cost)
    ]));
  }

  async function attention(me) {
    const alerts = [];
    const item = (active,path,label) => { if (active) alerts.push(`<li>${link(path,label)}</li>`); };
    if (me.roles.some(r=>read.includes(r))) {
      const budgets = await all('/budgets?limit=500');
      const near = budgets.filter(b=>percent(b)>=80);
      item(near.length,'budgets',`Budgets at or above 80% (${near.length})`);
    }
    if (full(me)) {
      const [models,health,prices,tools,usage] = await Promise.all([
        all('/models?limit=500'), api('/health'), api('/price-proposals?status=pending&limit=1'),
        api('/tool-reviews?limit=1'),api('/unpriced-usage?limit=1')
      ]);
      item(usage.items.length,'unpriced','Unpriced usage');
      item(models.some(m=>m.price_warnings.length),'models','Missing routes or prices');
      item(models.some(m=>m.status==='pending'),'models','Models awaiting approval');
      item(prices.items.length,'proposals','Pending price proposals');
      item(tools.items.length,'reviews','Pending tool reviews');
      item(health.price_sources.some(s=>s.standing==='failing'),'sources','Failing price sources');
      item(health.instances.some(i=>i.reconciliation?.alert),'health','Missing usage reports');
    }
    return me.roles.some(r=>read.includes(r)) ? `<section class="panel section-gap"><div class="panel-head"><h2>Needs attention</h2></div>${alerts.length ? '<ul>'+alerts.join('')+'</ul>' : '<p>No outstanding items.</p>'}</section>` : '';
  }

  register({path:'overview', title:'Overview', icon:'layout-dashboard', group:'Spending', roles:spending,
    async render({me}) {
      const by = lead(me) ? 'user' : 'team';
      const [people,models,alerts] = await Promise.all([
        ...[by,'model'].map(d=>all(reportPath({period:'month',by:d,limit:500}))), attention(me)
      ]);
      function panel(items,dimension) {
        const rows = items.map(r=>({name:r[dimension] || 'Unknown',value:+r.cost, sub:count(r.requests)+(r.requests===1?' request':' requests')}))
          .sort((a,b)=>b.value-a.value).slice(0,8);
        return `<section class="panel"><div class="panel-head"><h2>Spending by ${dimension==='user'?'member':dimension}</h2><span class="end">${link('spending?by='+dimension,'All '+dimension+'s')}</span></div>${rows.length?hbars(rows):'<p>No spending yet.</p>'}</section>`;
      }
      return pageHeader('Overview','This month so far') +
        `<section class="panel"><div class="panel-head"><h2>Monthly spending</h2></div><strong class="total">${money(models.reduce((sum,m)=>sum+Number(m.cost),0))}</strong> · ${count(models.reduce((n,m)=>n+m.requests,0))} requests</section>
        <div class="grid cols-2 section-gap">${panel(people,by)}${panel(models,'model')}</div>` + alerts;
    }});

  register({path:'spending',title:'Spending',icon:'chart-column',group:'Spending',roles:spending,
    async render({query}) {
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
      const rows = await all(reportPath({...params,limit:500}));
      const controls = `<form class="filters" id="report">
        ${select('month','Month',months,month)}${select('period','Intervals',['month','week','day','hour'],period)}
        ${select('by','Group by',dimensions,by)}
        <button class="btn primary">Apply</button>${link('spending','Clear filters')}</form>`;
      const drill = r => {
        if (r[by]==null) return 'Unknown';
        const next = new URLSearchParams(query);
        next.set(by,r[by]);
        next.set('by',by==='model'?'route':'model');
        return link('spending?'+next,r[by]);
      };
      const html = pageHeader('Spending',`${date(range.from)} to ${range.to? date(range.to)+' (exclusive)' : 'now'} · ${esc(calendar.time_zone)}`,
        `<a class="btn" download href="/api/v1/spending/export?${esc(new URLSearchParams(params))}">Export CSV</a>`) +
        controls + filters.map(d=>`<p>${title(d)} · ${esc(params[d])}</p>`).join('') +
        table('Spending by '+by,['Period start',title(by),'Requests','Cost'],rows.map(r=>[date(r.period_start),drill(r),count(r.requests),amount(r.cost)]));
      return {html, bind(root) {
        $('#report',root).onsubmit = event=>{
          event.preventDefault();
          for (const [key,value] of new FormData(event.currentTarget)) query.set(key,value);
          location.hash = '/spending?'+query;
        };
      }};
    }});

  function budgetTable(items, editable, defaults=false) {
    const name = defaults ? 'Default budgets' : 'Current budgets';
    const columns = defaults ? ['Owner','Period','Limit'] :
      ['Owner','Period','Limit','Spent','Left','Used','Resets'];
    if (editable) columns.push('Actions');
    return table(name,columns,items.map((b,i)=>{
      const row = [defaults ? title(b.owner) : `${title(b.owner)} · ${esc(b.owner_id)} <span class="muted">#${esc(b.id)}</span>`,esc(period(b)),amount(b.limit)];
      if (!defaults) row.push(amount(b.spent),amount(b.remaining),used(b),reset(b));
      if (editable) row.push(`<button class="btn sm" data-edit="${i}">Edit</button> <button class="btn sm danger" data-remove="${i}">Remove</button>`);
      return row;
    }));
  }

  function addBudget(defaults) {
    const target = defaults ? 'default budget' : 'budget';
    const form = dialog('New '+target,select('owner','Owner',owners) +
      (defaults ? '' : field('id','Owner ID')) +
      select('period','Period',['hour','day','week','month','custom'],'month') +
      `<div id="custom" hidden>${field('length','Duration (for example 6h)')}${field('start','First start with time zone offset')}</div>` +
      field('limit','Limit in dollars','inputmode="decimal"'), 'Create', async data=>{
        await api(defaults?'/default-budgets':'/budgets',{method:'POST',body:Object.fromEntries(data)});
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
    dialog(action+' '+what,`<p>${title(b.owner)} ${esc(b.owner_id)} · ${esc(period(b))} · ${amount(b.limit)}</p>` +
      (remove ? '<p>This limit will no longer apply.</p>' :
        field('limit','Limit in dollars',`value="${esc(b.limit)}" inputmode="decimal"`)),
      remove?'Remove':'Save',async data=>{
        if (remove) await api(path+'?version='+b.version,{method:'DELETE'});
        else await api(path,{method:'PATCH',body:{version:b.version,limit:data.get('limit')}});
        return remove?'Budget removed.':'Budget updated.';
      });
  }

  function memberTable(members) {
    return table('Team members',['Member','Team','Personal budget'],members.map(m=>[
      person('user',m.id),person('team',m.team),
      m.near_limit ? status('warning','Near or at a limit') : 'No warnings'
    ]));
  }
  async function members(teams) {
    return (await Promise.all(teams.map(async team=>
      (await all('/team-members?team='+encode(team)+'&limit=500')).map(m=>({...m,team}))))).flat();
  }

  register({path:'budgets',title:'Budgets',icon:'wallet',group:'Spending',roles:read,
    async render({me}) {
      const editable = canWrite(me);
      const [items,defaults,team] = await Promise.all([
        all('/budgets?limit=500'),full(me)?all('/default-budgets'):[],lead(me)?members(me.teams):[]
      ]);
      items.sort((a,b)=>percent(b)-percent(a));
      const actions = (full(me)?'<a class="btn" download href="/api/v1/export">Export JSON</a>':'')+
        (editable?'<button class="btn" id="import">Import</button><button class="btn" id="new-default">New default</button><button class="btn primary" id="new-budget">New budget</button>':'');
      const html = pageHeader('Budgets','Closest to the limit first. Warnings begin at 80%.',actions)+
        budgetTable(items,editable) + (full(me)?budgetTable(defaults,editable,true):memberTable(team));
      return {html,bind(root) {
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
  async function detail(me, owner, id) {
    if (!owners.includes(owner) || (lead(me) && owner==='organization')) throw new Error('Your roles do not allow this page.');
    const path = resource(owner)+'/'+encode(id);
    const filter = new URLSearchParams({[owner]:id});
    const [record,budgets,report,recent,team] = await Promise.all([
      full(me)?api(path):null,
      lead(me)&&owner==='user'?[]:all('/budgets?owner='+owner+'&owner_id='+encode(id)),
      api(reportPath({[owner]:id,period:'month'})),
      owner==='organization'?api('/spending/requests?'+filter):api('/requests?'+filter),
      owner==='team'?members([id]):[]
    ]);
    const block = !record?.blocked;
    const action = block?'Block':'Unblock';
    const editable = canWrite(me)&&owner!=='organization';
    const html = pageHeader(id,`${title(owner)} · ${amount(report.totals.cost)} this month · ${link('people','People and teams')}`,
      editable ? `<button id="block" class="btn ${block?'danger':''}">${action}</button>`:'') +
      (record?.blocked ? status('critical','Blocked'):'')+
      (lead(me)&&owner==='user'?'':budgetTable(budgets,false))+
      (owner==='team'?memberTable(team):'')+
      (owner==='organization'? table('Recent charges',['Started','User','Model','Cost'],recent.items.map(r=>[date(r.started_at),esc(r.user),esc(r.model),amount(r.cost)])):requests(recent.items));
    return {html,bind(root) {
      if (!editable) return;
      $('#block',root).onclick = ()=>dialog(action+' '+owner,
        `<p>${esc(id)}</p><p>${block?'The next request will be refused.':'Policy and budget checks will still apply.'}</p>`,
        action, async ()=>{
          await api(path+'/'+action.toLowerCase(),{method:'POST',body:{version:record.version}});
          return action+'ed '+id+'.';
        });
    }};
  }

  register({path:'people',title:'People and teams',icon:'users',group:'Spending',roles:read,
    async render({me,parts}) {
      if (parts.length===2) return detail(me,...parts);
      const header = pageHeader('People and teams','Choose a record to see current spending and recent activity.');
      if (lead(me)) return header+table('Teams',['Team'],me.teams.map(id=>[person('team',id)]))+memberTable(await members(me.teams));
      const groups = await Promise.all(owners.map(async owner=>{
        const records = await all(resource(owner)+'?limit=500');
        return table(title(owner)+'s',owner==='organization'?['Organization','Created']:[title(owner),'Created','Access'],
          records.map(r=>[person(owner,r.id),date(r.created_at),
            ...(owner==='organization'?[]:[r.blocked?status('critical','Blocked'):status('good','Active')])]));
      }));
      return header+groups.join('');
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
      return pageHeader('My usage',`${amount(report.totals.cost)} spent this month · ${count(report.totals.requests)} requests`,
        '<a class="btn" download href="/api/v1/my/spending/export?period=month&by=model">Export CSV</a>') +
        budgetTable(budgets,false) + requests(recent.items) +
        table('Available models',['Model','Group','Current prices'],models.data.map(m=>[esc(m.id),esc(m.owned_by),prices(m.prices)]));
    }});
})();
