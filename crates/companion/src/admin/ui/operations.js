// Operations pages share the dashboard's authenticated API and navigation.
(() => {
  'use strict';
  const {register, api, $, esc, status, pageHeader, table, dialog, refresh, count} = window.dashboard;
  const roles = ['admin','viewer'];
  const admin = me => me.roles.includes('admin');
  const text = value => esc(value ?? '—');
  const time = value => value ? esc(value.slice(0,19).replace('T',' ')) + ' UTC' : '—';
  const data = value => value == null ? '<p>None</p>' :
    `<pre class="def">${esc(JSON.stringify(value,null,2))}</pre>`;
  const link = (path,label) => `<a href="#/${esc(path)}">${esc(label)}</a>`;
  const button = (label,name,id,style='') =>
    `<button class="btn ${style}" data-${name}="${esc(id)}">${esc(label)}</button>`;
  const next = (path,query,page) => {
    if (!page.next_before) return '';
    const params = new URLSearchParams(query);
    params.set('before',page.next_before);
    return link(path+'?'+params,'Older records');
  };
  const field = (name,label,value='',choices=null,type='text') => {
    const control = choices ?
      `<select class="input" name="${name}">${choices.map(v=>`<option value="${v}" ${value===v?'selected':''}>${v.replaceAll('_',' ')||'All'}</option>`).join('')}</select>` :
      `<input class="input" type="${type}" name="${name}" value="${esc(value)}">`;
    return `<label class="field">${label}${control}</label>`;
  };
  function filters(path,query,fields) {
    return `<form class="filters" id="filters">
      ${fields.map(([name,label,choices,type])=>field(name,label,query.get(name)||'',choices,type)).join('')}
      <button class="btn primary">Search</button>${link(path,'Reset')}</form>`;
  }
  function bindSearch(root,path,grouped=false) {
    $('#filters',root).onsubmit = event => {
      event.preventDefault();
      const params = new URLSearchParams();
      for (const [key,value] of new FormData(event.currentTarget)) if (value) params.set(key,value);
      if (grouped) params.set('view','refusals');
      const hash = '#/'+path+'?'+params;
      if (location.hash === hash) refresh();
      else location.hash = hash;
    };
  }

  function timeRange(query) {
    const params = new URLSearchParams(query);
    for (const key of ['from','until']) if (params.has(key))
      params.set(key,Date.parse(params.get(key)+'Z')/1000);
    return params;
  }
  const auditFields = [
    ['user','Caller'],['team','Team'],['model','Model'],['server','MCP server'],['tool','Tool'],
    ['outcome','Outcome',['','allowed','refused']],['reason','Reason'],
    ['from','From (UTC)',null,'datetime-local'],['until','Until (UTC)',null,'datetime-local']
  ];
  const result = d => d.allowed ? status('good','Allowed') : status('critical','Refused');
  const target = d => text([d.server,d.tool].filter(Boolean).join(' / ') || d.model);
  const detail = d => `<details><summary>${text(d.reason)}</summary>${data(d)}</details>`;

  async function trail(id,query) {
    const page = await api('/decisions?'+new URLSearchParams({request_id:id}));
    return pageHeader('Decision trail',link('audit?'+query,'Audit log')+' · '+esc(id)) +
      table('Checks in order',['Time','Check','Target','Outcome','Reason and details','Policy version','Budgets'],
        page.items.map(d=>[time(d.recorded_at),text(d.point),target(d),result(d),detail(d),text(d.policy_version),text(d.budget_ids?.join(', '))])) +
      table('Charges',['Request','Price version','Cost'],(page.charges||[]).map(c=>
        [text(c.request_id),text(c.price_version),'$'+text(c.cost)]),'No retained charges for this request.');
  }
  register({path:'audit',title:'Audit log',icon:'scroll-text',group:'Operations',roles:[...roles,'team_lead'],
    async render({query,parts}) {
      if (parts[0]) return trail(parts[0],query);
      const params = timeRange(query);
      const grouped = params.get('view')==='refusals';
      params.set('view',grouped?'refusals':'decisions');
      const page = await api('/decisions?'+params);
      const switchView = new URLSearchParams(query);
      switchView.delete('before');
      switchView.delete('outcome');
      switchView.set('view',grouped?'decisions':'refusals');
      if (!grouped && !query.has('from') && !query.has('until'))
        switchView.set('from', new Date(Date.now()-7*86400000).toISOString().slice(0,16));
      const fields = grouped ? auditFields.filter(([name])=>name!=='outcome') : auditFields;
      const html = pageHeader('Audit log','Open a reason for the recorded evidence.',
        link('audit?'+switchView,grouped?'Individual decisions':(!query.has('from')&&!query.has('until')?'Refusals by day (last 7 days)':'Refusals by day'))) +
        filters('audit',query,fields) +
        (grouped ? table('Refusals by day',['Day (UTC)','Reason','Count'],page.refusals.map(r=>{
          const details = new URLSearchParams(query);
          details.set('view','decisions');
          details.set('outcome','refused');
          if (!details.has('reason')) details.set('reason',r.reason);
          const end = new Date(Date.parse(r.day)+86400000).toISOString().slice(0,16);
          if (!details.get('from') || details.get('from')<r.day) details.set('from',r.day+'T00:00');
          if (!details.get('until') || details.get('until')>end) details.set('until',end);
          return [esc(r.day),link('audit?'+details,r.reason),count(r.count)];
        })) : table('Decisions',['Time','Caller','Team','Target','Outcome','Reason and details','Request'],
          page.items.map(d=>[time(d.recorded_at),text(d.user||d.caller_kind),text(d.team),target(d),result(d),detail(d),
            d.request_id?link('audit/'+encodeURIComponent(d.request_id)+'?'+query,'View trail'):'—']))) +
        next('audit',query,page);
      return {html,bind(root){bindSearch(root,'audit',grouped);}};
    }
  });

  function targetLink(change) {
    const id = encodeURIComponent(change.target_id);
    const paths = {
      user:'people/user/'+id, team:'people/team/'+id, organization:'people/organization/'+id,
      role_mapping:'access', agent:'access', budget:'budgets', default_budget:'budgets',
      mcp_tool:'reviews/'+id, model:'models', model_group:'models', provider_route:'prices/'+id,
      price_proposal:'proposals/'+id, price_version:'prices/'+change.after?.route_id
    };
    const path = paths[change.target_kind];
    const label = change.target_kind+' · '+change.target_id;
    return path && change.after ? link(path,label) : text(label);
  }
  register({path:'changes',title:'Change history',icon:'history',group:'Operations',roles,
    async render({query}) {
      const page = await api('/changes?'+timeRange(query));
      const html = pageHeader('Change history','Changes by people, agents and automated sources.') +
        filters('changes',query,[['admin','Actor ID'],['actor_kind','Actor type',['','person','agent','source','settings']],
          ['action','Action'],['target_kind','Target type'],['target_id','Target ID'],
          ['from','From (UTC)',null,'datetime-local'],['until','Until (UTC)',null,'datetime-local']]) +
        table('Changes',['Time','Actor','Interface','Action','Target','Values'],page.items.map(c=>[
          time(c.recorded_at),text(c.admin)+' · '+text(c.actor_kind),text(c.interface),text(c.action),targetLink(c),
          `<details><summary>Before and after</summary><h3>Before</h3>${data(c.before)}<h3>After</h3>${data(c.after)}</details>`
        ])) + next('changes',query,page);
      return {html,bind(root){bindSearch(root,'changes');}};
    }
  });

  register({path:'reviews',title:'Tool reviews',icon:'wrench',group:'Operations',roles,
    async render({me,query,parts}) {
      if (!parts[0]) {
        const page = await api('/tool-reviews?'+query);
        return pageHeader('Tool reviews','New and changed definitions stay hidden until approved.') +
          table('Pending definitions',['Server','Tool','First seen','Definition'],page.items.map(r=>[
            text(r.server),text(r.tool),time(r.first_seen_at),link('reviews/'+r.id,'Compare')
          ]),'No pending definitions.') + next('reviews',query,page);
      }
      const path = '/tool-reviews/'+encodeURIComponent(parts[0]);
      const r = await api(path);
      const actions = r.state==='pending' && admin(me) ?
        button('Reject','decision','reject','danger') + button('Approve','decision','approve','primary') :
        status('neutral',r.state);
      const html = pageHeader('Compare definitions',link('reviews','Tool reviews')+
        ' · '+text(r.server)+' / '+text(r.tool),actions) +
        `<div class="grid cols-2"><section class="panel"><h2>Last approved</h2>${data(r.last_approved)}</section>
        <section class="panel"><h2>Submitted definition</h2>${data(r.definition)}</section></div>`;
      return {html,bind(root) {
        for (const control of root.querySelectorAll('[data-decision]')) {
          control.onclick = () => dialog(control.textContent+' definition',`<p>${text(r.server)} / ${text(r.tool)}</p>`,
            control.textContent,async ()=>{
              try {
                await api(path+'/'+control.dataset.decision,{method:'POST'});
              } catch (error) {
                if (error.status !== 409) throw error;
                // The id changes with the definition. Show the replacement or
                // the decision made by another administrator before trying again.
                let before;
                do {
                  const page = await api('/tool-reviews?limit=500'+(before?'&before='+before:''));
                  const current = page.items.find(item=>item.server===r.server && item.tool===r.tool);
                  if (current) {
                    location.hash = '#/reviews/'+current.id;
                    return 'The definition changed. Review it again.';
                  }
                  before = page.next_before;
                } while (before);
                return 'Another administrator decided this review.';
              }
              location.hash = '#/reviews';
              return 'Decision recorded.';
            });
        }
      }};
    }
  });

  const sets = ['read','read_access','read_health','propose_prices','manage_budgets','remove_budgets',
    'manage_models','remove_models','approve_models','approve_prices','block_callers','review_tool_definitions',
    'set_prices','read_spending','read_prices','read_own_usage','read_identity'];
  function editAgent(agent) {
    const choices = [...new Set([...sets,...agent.permission_sets])].map(name=>`<label class="checkbox">
      <input type="checkbox" name="sets" value="${esc(name)}" ${agent.permission_sets.includes(name)?'checked':''}>
      ${esc(name.replaceAll('_',' '))}</label>`).join('');
    dialog('Permission sets',`<p>${text(agent.issuer)} · ${text(agent.subject)}</p>
      <div class="form-grid">${choices}</div>`,'Save',async form=>{
        await api('/agents/'+agent.id,{method:'PATCH',body:{version:agent.version,permission_sets:form.getAll('sets')}});
        return 'Permissions updated.';
      });
  }
  function addMapping() {
    dialog('Add role mapping',field('issuer','Issuer')+field('claim','Claim')+field('value','Value')+
      field('role','Role','viewer',['viewer','developer','finance_viewer','team_lead','agent','admin'])+
      '<p>For a team lead, enter teams or a claim containing their names.</p>'+
      '<label class="field">Teams (one per line)<textarea class="input" name="teams"></textarea></label>'+field('team_claim','Team claim'),'Add mapping',async form=>{
        const body = Object.fromEntries(form);
        if (body.teams) body.teams = body.teams.split('\n').filter(Boolean);
        else delete body.teams;
        if (!body.team_claim) delete body.team_claim;
        await api('/role-mappings',{method:'POST',body});
        return 'Role mapping added.';
      });
  }
  register({path:'access',title:'Access',icon:'shield-check',group:'Administration',roles,
    async render({me}) {
      const [mappings,agents] = await Promise.all([api('/role-mappings'),api('/agents')]);
      const actions = admin(me) ? ['Actions'] : [];
      const html = pageHeader('Access','Roles come from identity provider claims.',
        admin(me)?button('Add role mapping','add','','primary'):'') +
        table('Role mappings',['Issuer','Claim','Value','Role','Teams',...actions],mappings.items.map((m,i)=>[
          text(m.issuer),text(m.claim),text(m.value),text(m.role),m.team_claim?'Claim '+text(m.team_claim):m.teams?.map(esc).join('<br>')||'—',
          ...(admin(me)?[button('Remove','remove',i)]:[])
        ])) +
        table('Agent permissions',['Agent','Issuer','Subject','Permission sets',...actions],agents.items.map((a,i)=>[
          text(a.display_name),text(a.issuer),text(a.subject),text(a.permission_sets.join(', ')||'None'),
          ...(admin(me)?[button('Edit','agent',i)]:[])
        ]),'No agents have signed in.');
      return {html,bind(root) {
        if (!admin(me)) return;
        $('[data-add]',root).onclick = addMapping;
        for (const control of root.querySelectorAll('[data-agent]'))
          control.onclick = ()=>editAgent(agents.items[control.dataset.agent]);
        for (const control of root.querySelectorAll('[data-remove]')) {
          const mapping = mappings.items[control.dataset.remove];
          control.onclick = ()=>dialog('Remove role mapping',data(mapping),'Remove',async ()=>{
            await api('/role-mappings/'+mapping.id,{method:'DELETE'});
            return 'Role mapping removed.';
          });
        }
      }};
    }
  });

  const seconds = n => n == null ? '—' : Number(n).toLocaleString('en-US')+' s';
  function reconciliation(r) {
    if (!r) return status('neutral','No comparison reported');
    if (!r.counters || !r.compared_from || !r.compared_until) return status('pending','Awaiting comparison');
    const reports = r.counters.reports;
    const over = Object.entries(r.counters).some(([name,c])=>
      Math.max(c.shortfall,c.excess)>(name==='reports'?r.tolerance_reports:r.tolerance_tokens));
    const indicator = r.alert ? status('critical','Check counts') :
      over ? status('warning','Difference settling') : status('good','Within tolerance');
    return indicator +
      (reports ? `<p>${count(reports.shortfall)} missing · ${count(reports.excess)} extra</p>` : '') +
      `<details><summary>Comparison details</summary>${data(r)}</details>`;
  }
  register({path:'health',title:'System health',icon:'server',group:'Administration',roles,
    async render() {
      const h = await api('/health');
      return pageHeader('System health','Last charge '+time(h.last_charged_at)+' · Spending rollup lag '+seconds(h.rollup_lag_seconds)) +
        table('Companion instances',['Instance','Status','Last seen','Latest delay','Peak delay (5 min)','Report counts'],
          h.instances.map(i=>[text(i.host)+' · '+text(i.id)+'<br>'+text(i.version),i.up?status('good','Up'):status('critical','Down'),
            time(i.seen_at),seconds(i.usage_reports.latest_delay_seconds),seconds(i.usage_reports.max_delay_seconds),reconciliation(i.reconciliation)])) +
        table('Price sources',['Source','Standing','Activity'],h.price_sources.map(s=>[
          text(s.name),text(s.standing),s.running?'Running':'Idle'
        ]),'No price sources configured.') +
        table('Background jobs',['Instance','Job','Last start','Last success','Last failure','Last error'],
          h.instances.flatMap(i=>i.jobs.map(j=>[text(i.host),text(j.name),time(j.last_started_at),time(j.last_success_at),time(j.last_failure_at),text(j.last_error)])));
    }
  });
})();
