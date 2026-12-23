// Operations pages share the dashboard's authenticated API and navigation.
(() => {
  'use strict';
  const {register, api, $, esc, status, pageHeader, table, dialog, notify, refresh, count} = window.dashboard;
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
  const sum = (counts,name) => counts.reduce((total,c)=>total+c[name],0);
  const target = d => d.tool_counts ?
    `${count(sum(d.tool_counts,'shown'))} of ${count(sum(d.tool_counts,'offered'))} tools shown` :
    text([d.server,d.tool].filter(Boolean).join(' / ') || d.model);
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

  register({path:'tool-access',title:'Tool access',icon:'search',group:'Operations',roles,
    async render({query}) {
      const asked = ['server','tool'].every(name=>query.get(name)) && ['user','team'].some(name=>query.get(name));
      let answer = '<p>Name a person or an API key (key:team#name), or a team for its keys without a name, and one tool. Leave the server’s name out of the tool’s name.</p>';
      if (asked) {
        const r = await api('/tool-access?'+query);
        const c = r.caller;
        answer = `<section class="panel"><p>${r.visible ? status('good','Not hidden') : status('critical','Hidden')} ${text(r.explanation)}</p></section>` +
          table('What each check says',['Check','Answer'],[
            ['Caller',`Team ${text(c.team)}, organization ${text(c.organization)}, roles ${text(c.roles.join(', ')||null)}, as in the latest MCP request at ${time(c.seen_at)}`],
            ['Blocked',text(r.blocked||'No')],
            ['Policy',(r.policy.allowed?'Allows it':'Does not allow it')+' · '+text(r.policy.reason)+' · Version '+text(r.policy.version)],
            ['Tool review',text(r.review||'Does not hide it')]
          ]);
      }
      const html = pageHeader('Tool access','Why a caller sees or does not see a tool.') +
        filters('tool-access',query,[['user','User ID'],['team','Team (API keys)'],['server','Server'],['tool','Tool']]) + answer;
      return {html,bind(root){bindSearch(root,'tool-access');}};
    }
  });

  function targetLink(change) {
    const id = encodeURIComponent(change.target_id);
    const paths = {
      user:'people/user/'+id, team:'people/team/'+id, organization:'people/organization/'+id,
      role_mapping:'access', agent:'access', budget:'budgets', default_budget:'budgets',
      mcp_tool:'reviews/'+id, mcp_review_mode:'reviews', model:'models', model_group:'models', provider_route:'prices/'+id,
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

  // What review does to a tool under the mode in force. The policy still decides who may use it.
  // During an upgrade an instance of an earlier release may answer, which does not say.
  const effect = r => r.withheld===undefined ? status('pending','Not known until the upgrade is complete') :
    r.withheld==='rejected' ? status('critical','Rejected, not usable') :
    r.withheld ? status('pending','Waits for approval') :
    r.change==='wording' && r.mode==='require' ? status('good','Usable, approved text shown') : status('good','Usable');
  const changes = {new:'Never approved',wording:'Behaviour unchanged',behaviour:'Behaviour'};
  const modeNotes = {
    off:'Definitions are not recorded.',
    record:'New and changed definitions are recorded and stay usable unless rejected.',
    require:'New tools and changed behaviour wait for approval. Changed text waits while callers see the approved text.'
  };
  const sources = {admin:'chosen by an admin',settings:'from the settings file',default:'the default',deployment:'same as all servers'};
  const reviewRows = items => items.map(r=>[text(r.server),text(r.tool),
    text(changes[r.change])+(r.rejected_before?'<br>Rejected earlier':''),
    effect(r),time(r.first_seen_at),link('reviews/'+r.id,'Compare')]);
  const reviewColumns = ['Server','Tool','Change','For callers','First seen','Definition'];

  // `server` is null for all servers without a mode of their own, and undefined to ask for one.
  function changeMode(modes,server,current,waiting) {
    dialog('Change review mode',(server===undefined ?
        field('server','Server name in agentgateway')+'<p>A mode can be set before the server has listed any tools.</p>' :
        `<p>${server===null?'All servers without a mode of their own':text(server)}</p>`)+
      field('mode','Mode',current.mode,['off','record','require','inherit'])+
      `<ul>${Object.entries(modeNotes).map(([mode,note])=>`<li>${mode}: ${esc(note)}</li>`).join('')}
        <li>inherit: remove the choice made here. Then ${server===null?'the settings file or the default applies':
          'the settings file’s mode for the server applies or, without one, the mode of all servers'}.</li></ul>`+
      (waiting ? `<p>${count(waiting)} tools are new or changed their behaviour. In the mode “require” they stop until someone approves them, so approve them first.</p>` : ''),
      'Change mode',async form=>{
        const name = server===undefined ? form.get('server').trim() : server;
        if (name==='') throw new Error('Name one server.');
        await api('/tool-review-modes',{method:'PATCH',body:{server:name,mode:form.get('mode'),version:modes.version}});
        return 'Review mode changed.';
      });
  }
  // Approves the reviews that `shown` names: those pending when the page was loaded. A definition
  // that arrived or was replaced since is not among what the admin could see.
  async function approvePending(server,shown) {
    const tools = [];
    let before;
    do {
      const page = await api('/tool-reviews?'+new URLSearchParams({server,limit:500,...(before?{before}:{})}));
      if (page.pending_set !== shown) {
        refresh();
        notify('The pending definitions changed since this page showed them. Here is what is pending now.');
        return;
      }
      tools.push(...page.items);
      before = page.next_before;
    } while (before);
    dialog('Approve all pending definitions',`<p>${text(server)}: ${count(tools.length)} tools</p>
      <ul>${tools.map(r=>`<li>${text(r.tool)}: ${text(changes[r.change])}${r.rejected_before?', rejected earlier':''}</li>`).join('')}</ul>
      <p>Nothing is approved if any of them changes first.</p>`,
      'Approve all',async ()=>{
        const answer = await api('/tool-reviews/approve-pending',{method:'POST',body:{server,pending_set:shown}});
        return count(answer.approved)+' definitions approved.';
      });
  }

  register({path:'reviews',title:'Tool reviews',icon:'wrench',group:'Operations',roles,
    async render({me,query,parts}) {
      if (!parts[0]) {
        const state = query.get('state') || 'pending';
        const rejected = new URLSearchParams({state:'rejected',...(query.get('server')?{server:query.get('server')}:{})});
        // Read first: what is pending then is what "Approve all pending" may cover, so nothing newer
        // than the definitions below.
        // During an upgrade an instance of an earlier release may answer. It knows neither modes nor
        // rejected tools, but it has the pending definitions.
        let upgrading = false;
        const olderAnswered = error => {
          if (error.status !== 404 && error.status !== 400) throw error;
          upgrading = true;
          return null;
        };
        const modes = await api('/tool-review-modes').catch(olderAnswered);
        const [page,refused] = await Promise.all([api('/tool-reviews?'+query),
          state==='pending'&&!query.has('before')?api('/tool-reviews?'+rejected).catch(olderAnswered):null]);
        const actions = admin(me) ? ['Actions'] : [];
        const titles = {pending:'Pending definitions',approved:'Approved definitions',rejected:'Rejected tools'};
        const html = pageHeader('Tool reviews',modes?esc(modeNotes[modes.mode]):'',modes&&admin(me)?button('Set a server’s mode','mode','new'):'') +
          (upgrading ? '<p>An instance of an earlier release answered. Load this page again when the upgrade is complete to see everything.</p>' : '') +
          (modes ? table('Review modes',['Server','Mode','Pending','Waiting for approval','Rejected',...actions],[
            ['All servers without their own mode',text(modes.mode)+' ('+sources[modes.source]+')','—','—','—',
              ...(admin(me)?[button('Change mode','mode','-1')]:[])],
            ...modes.servers.map((s,i)=>[text(s.server),text(s.mode)+' ('+sources[s.source]+')',
              link('reviews?'+new URLSearchParams({server:s.server}),count(s.pending)),s.mode==='require'?count(s.needs_approval):'—',
              link('reviews?'+new URLSearchParams({server:s.server,state:'rejected'}),count(s.rejected)),
              ...(admin(me)?['<div class="row-actions">'+button('Change mode','mode',i)+(s.pending?button('Approve all pending','bulk',i):'')+'</div>']:[])])
          ]) : '') +
          filters('reviews',query,[['server','Server'],['state','State',['pending','approved','rejected']]]) +
          table(titles[state]||'Definitions',reviewColumns,reviewRows(page.items),
            state==='pending'?'No pending definitions.':'No definitions.') + next('reviews',query,page) +
          (refused?.items.length ? table('Rejected tools',reviewColumns,reviewRows(refused.items)) +
            (refused.next_before ? link('reviews?'+rejected,'All rejected tools') : '') : '');
        return {html,bind(root) {
          bindSearch(root,'reviews');
          for (const control of root.querySelectorAll('[data-mode]')) {
            if (control.dataset.mode==='new') {
              control.onclick = () => changeMode(modes,undefined,modes,0);
              continue;
            }
            const s = modes.servers[control.dataset.mode];
            const waiting = s ? s.needs_approval : modes.servers.filter(s=>s.source==='deployment').reduce((n,s)=>n+s.needs_approval,0);
            control.onclick = () => changeMode(modes,s?s.server:null,s||modes,waiting);
          }
          for (const control of root.querySelectorAll('[data-bulk]'))
            control.onclick = () => {
              const s = modes.servers[control.dataset.bulk];
              approvePending(s.server,s.pending_set).catch(error=>notify(error.message));
            };
        }};
      }
      const path = '/tool-reviews/'+encodeURIComponent(parts[0]);
      const r = await api(path);
      const actions = admin(me) ?
        (r.state==='rejected'?'':button('Reject','decision','reject','danger')) +
        (r.state==='approved'?'':button('Approve','decision','approve','primary')) : '';
      const html = pageHeader('Compare definitions',link('reviews','Tool reviews')+
        ' · '+text(r.server)+' / '+text(r.tool)+' · '+text(r.state)+(r.change?' · '+text(changes[r.change]):'')+
        (r.rejected_before?' · Rejected earlier':''),effect(r)+actions) +
        (r.withheld==='rejected' ? '<p>This tool stays unusable, also when its server changes it, until an admin approves it.</p>' : '') +
        `<div class="grid cols-2"><section class="panel"><h2>Last approved</h2>${data(r.last_approved)}</section>
        <section class="panel"><h2>Submitted definition</h2>${data(r.definition)}</section></div>`;
      return {html,bind(root) {
        for (const control of root.querySelectorAll('[data-decision]')) {
          control.onclick = () => dialog(control.textContent+' definition',`<p>${text(r.server)} / ${text(r.tool)}</p>`+
            (control.dataset.decision==='reject'?'<p>Nobody can use the tool until an admin approves it, unless the review mode of its server is “off”.</p>':''),
            control.textContent,async ()=>{
              try {
                await api(path+'/'+control.dataset.decision,{method:'POST',body:{version:r.version}});
              } catch (error) {
                if (error.status !== 409) throw error;
                // The id changes with the definition. Show the replacement, which may need no
                // decision, or the decision made by another administrator.
                for (const state of ['pending','approved','rejected']) {
                  let before;
                  do {
                    // An instance of an earlier release refuses these filters. What to say is then
                    // still that the review changed.
                    const page = await api('/tool-reviews?'+new URLSearchParams({state,server:r.server,limit:500,...(before?{before}:{})}))
                      .catch(failure => { throw failure.status===400 ? error : failure; });
                    const current = page.items.find(item=>item.tool===r.tool);
                    if (current) {
                      location.hash = '#/reviews/'+current.id;
                      return current.id===r.id ? 'Another administrator decided this review.' :
                        state==='pending' ? 'The definition changed. Review it again.' :
                        'The definition changed. This is where its review stands now.';
                    }
                    before = page.next_before;
                  } while (before);
                }
                throw error;
              }
              location.hash = '#/reviews';
              return 'Decision recorded.';
            });
        }
      }};
    }
  });

  const sets = ['read','read_access','read_health','propose_prices','manage_budgets','remove_budgets',
    'manage_models','remove_models','approve_models','approve_prices','block_callers','manage_keys','review_tool_definitions','manage_tool_review_modes',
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
