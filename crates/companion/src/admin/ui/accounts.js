(() => {
  "use strict";
  const {register, api, pageHeader, hbars, esc} = window.dashboard;
  register({path:'overview', title:'Overview', icon:'layout-dashboard', group:'Spending',
    roles:['admin','viewer','team_lead','finance_viewer'],
    async render({me}) {
      const by = me.roles.includes('team_lead') ? 'user' : 'team';
      const blocks = await Promise.all([by, 'model'].map(async dimension => {
        const report = await api('/spending?period=month&by=' + dimension);
        const rows = report.items.map(item=>({name:item[dimension] || 'Unknown', value:Number(item.cost)}));
        return `<section class="panel"><h2>Spending by ${esc(dimension)}</h2>${rows.length ? hbars(rows) : '<p>No spending yet.</p>'}</section>`;
      }));
      return pageHeader('Overview','This month so far') + `<div class="grid cols-2">${blocks.join('')}</div>`;
    }});
})();
