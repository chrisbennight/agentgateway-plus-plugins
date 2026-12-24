// API keys: creating and changing them, and what a key's page says about it.
(() => {
  "use strict";
  const {api, all, $, esc, status, dialog, secretDialog, go, refresh, notify, teamLabel, permissionSets} = window.dashboard;
  const encode = encodeURIComponent;
  // A key is `key:<name>`. An id with a `#` is the record an earlier release kept of a key listed
  // in the gateway's configuration. Such a key no longer works and has nothing to manage.
  const name = id => /^key:[^#]+$/.test(id) ? id.slice(4) : null;
  const periods = {'':'Default budgets', hour:'Hour', day:'Day', week:'Week', month:'Month', custom:'Custom'};
  const roles = {viewer:'Viewer: reads everything, changes nothing', finance_viewer:'Finance viewer: reads spending and prices',
    team_lead:'Team lead: reads the key’s own team', developer:'Developer: reads the key’s own usage',
    admin:'Admin: full control'};
  const words = value => value.replaceAll('_', ' ');

  const options = (choices, current) => Object.entries(choices).map(([value, label]) =>
    `<option value="${esc(value)}" ${value === current ? 'selected' : ''}>${esc(label)}</option>`).join('');
  const teamField = (teams, current) => `<label class="field">Team<select name="team" class="input">
    ${options({'':teamLabel(null), ...Object.fromEntries(teams.map(id => [id, teamLabel(id)]))}, current || '')}</select></label>`;
  // The teams a form offers, or null when the person went on to another page or dialog while they
  // were read. A form that opened then could write over a secret.
  async function teamChoices() {
    const page = location.hash;
    const teams = (await all('/teams?limit=500')).map(team => team.id);
    return location.hash === page && !$('#dialog').open ? teams : null;
  }
  const box = (field, value, label, checked) => `<label class="checkbox">
    <input type="checkbox" name="${field}" value="${esc(value)}" ${checked ? 'checked' : ''}> ${esc(label)}</label>`;

  const fullAdmin = `<div class="callout callout--warning" data-full-admin>${status('warning', 'Full admin')}
    <p>A full admin key can do everything an admin can. It can change budgets, prices, models and who has access,
    approve its own price proposals and create more admin keys, with nobody else’s approval. Whoever holds its secret holds all of that.</p></div>`;

  // Reaching models and tools, expiry, roles for access policies, and admin access.
  function settingsFields(key) {
    const kind = key.dashboard_role ? 'role' : key.permission_sets?.length ? 'sets' : '';
    const sets = [...new Set([...permissionSets, ...(key.permission_sets || [])])];
    // A role with a line break, or of only spaces, cannot be a line of the roles field. Editing
    // the field would rewrite it and change what access policies match, so it is then read-only.
    const unlisted = (key.roles || []).some(role => /[\r\n]/.test(role) || !role.trim());
    return `<fieldset class="choices"><legend>What it may reach</legend>
        ${box('model_access', 'on', 'Models', key.model_access ?? true)}
        ${box('tool_access', 'on', 'MCP tools', key.tool_access)}</fieldset>
      <label class="field">Expires (UTC, optional)<input class="input" type="datetime-local" name="expires_at" value="${esc(key.expires_at?.slice(0, 16) || '')}"></label>
      <label class="field">Roles for access policies (optional, one per line)<textarea class="input" name="roles" aria-describedby="roles-hint" ${unlisted ? 'readonly' : ''}>${esc((key.roles || []).join('\n'))}</textarea></label>
      <p class="hint" id="roles-hint">${unlisted
        ? 'A role of this key holds a line break or only spaces, which this field cannot keep. Change its roles through the API.'
        : 'Names your access policies can match, exactly as written. They give no dashboard or admin access.'}</p>
      <fieldset class="choices"><legend>Admin access</legend>
        <label class="field">Kind of access<select class="input" name="admin_kind">${options({'':'None', role:'Dashboard role', sets:'Limited admin permissions'}, kind)}</select></label>
        <div class="choices-part" data-kind="role">
          <label class="field">Dashboard role<select class="input" name="dashboard_role">${options(roles, key.dashboard_role || 'viewer')}</select></label>
          <p class="hint">A key with a dashboard role can sign in to this dashboard.</p>
          ${fullAdmin}</div>
        <div class="choices-part" data-kind="sets">
          <p class="hint">For programs and agents, on the admin API and MCP. A key with these permissions cannot sign in to this dashboard.</p>
          <div class="form-grid">${sets.map(set => box('permission_sets', set, words(set), key.permission_sets?.includes(set))).join('')}</div></div>
      </fieldset>`;
  }

  // Shows one part of a form and leaves what is hidden out of what it sends.
  function show(part, shown) {
    part.hidden = !shown;
    for (const input of part.querySelectorAll('input,select,textarea')) input.disabled = !shown;
  }
  function bindAccess(form) {
    const kind = $('[name=admin_kind]', form);
    const role = $('[name=dashboard_role]', form);
    const update = () => {
      for (const part of form.querySelectorAll('[data-kind]')) show(part, part.dataset.kind === kind.value);
      $('[data-full-admin]', form).hidden = role.value !== 'admin';
    };
    kind.onchange = role.onchange = update;
    update();
  }

  // One role on each line that holds anything, with its spaces: access policies match a role
  // exactly as it is written.
  const lines = text => text.split(/\r?\n/).filter(line => line.trim());

  // The settings a form holds, as the API takes them.
  function read(data) {
    const kind = data.get('admin_kind');
    const sets = kind === 'sets' ? data.getAll('permission_sets') : [];
    if (kind === 'sets' && !sets.length) throw new Error('Choose at least one permission.');
    return {
      model_access: data.has('model_access'),
      tool_access: data.has('tool_access'),
      roles: lines(data.get('roles')),
      dashboard_role: kind === 'role' ? data.get('dashboard_role') : null,
      permission_sets: sets,
    };
  }
  // A date and time field holds no zone; this one is read as UTC.
  const utc = value => value.length === 16 ? value + ':00Z' : value + 'Z';

  // Shows the secret of an answer, unless the person has left the page that asked for it, or has
  // closed that form and opened another dialog, which may hold another secret. Returns null, which
  // leaves the dialog as it is.
  function issued(answer, asked, title, done, made) {
    const lost = why => notify(`${made} ${why} before its secret arrived; replace the secret to get one.`);
    if (location.hash !== asked.page) lost('You left the page');
    else if (!asked.form.isConnected && $('#dialog').open) lost('You opened another dialog');
    else secretDialog(title, answer.secret, done);
    return null;
  }

  async function create() {
    const teams = await teamChoices();
    if (!teams) return;
    const modal = dialog('New API key',
      `<label class="field">Name<input class="input" name="name" required pattern="[A-Za-z0-9._\\-]{1,128}" aria-describedby="name-hint"></label>
      <p class="hint" id="name-hint">Letters, digits, dot, underscore and hyphen. A name is never used again.</p>
      ${teamField(teams)}
      <fieldset class="choices"><legend>Budget</legend>
        <label class="field">Period<select class="input" name="period">${options(periods, '')}</select></label>
        <div class="choices-part" data-budget>
          <label class="field">Limit in dollars<input class="input" name="limit" required inputmode="decimal"></label>
          <div class="choices-part" data-custom>
            <label class="field">Duration (for example 6h)<input class="input" name="length" required></label>
            <label class="field">First start with time zone offset<input class="input" name="start" required></label></div></div>
        <p class="hint">A budget set here replaces the default budgets. More can be added on the key’s page.</p></fieldset>
      ${settingsFields({})}`,
      'Create key', async data => {
        const asked = {page: location.hash, form: $('form', modal)};
        const body = {name: data.get('name'), team: data.get('team') || null, ...read(data)};
        if (data.get('expires_at')) body.expires_at = utc(data.get('expires_at'));
        if (data.get('period')) {
          const budget = {period: data.get('period'), limit: data.get('limit')};
          if (budget.period === 'custom') Object.assign(budget, {length: data.get('length'), start: data.get('start')});
          body.budgets = [budget];
        }
        const key = await api('/keys', {method: 'POST', body});
        return issued(key, asked, 'Secret of ' + key.id,
          () => go('#/people/key/' + encode(key.name), 'Created ' + key.id + '.'), `Created ${key.id}.`);
      });
    bindAccess(modal);
    const period = $('[name=period]', modal);
    period.onchange = () => {
      show($('[data-budget]', modal), period.value !== '');
      show($('[data-custom]', modal), period.value === 'custom');
    };
    period.onchange();
  }

  const change = (key, body) => api('/keys/' + encode(key.name), {method: 'PATCH', body: {version: key.version, ...body}});

  async function move(key) {
    const teams = await teamChoices();
    if (!teams) return;
    dialog('Move ' + key.id,
      `<p>The key keeps its id, its own budgets and its history. Its requests from now on count toward the team chosen here.</p>
      ${teamField(teams, key.team)}`,
      'Move key', async data => {
        const team = data.get('team') || null;
        await change(key, {team});
        return `Moved ${key.id} to ${teamLabel(team)}.`;
      });
  }

  function access(key) {
    const modal = dialog('Change access of ' + key.id, settingsFields(key), 'Save', async data => {
      const next = read(data);
      const same = (one, two) => JSON.stringify(one) === JSON.stringify(two);
      // Only what differs is sent: an expiry that has passed could not be sent again.
      const body = {};
      for (const field of ['model_access', 'tool_access', 'dashboard_role'])
        if (next[field] !== key[field]) body[field] = next[field];
      // Sent only when the field was changed. The field holds line endings its own way, so what it
      // holds now is compared with what it held, not with the key's roles.
      if (roles.value !== roles.defaultValue) body.roles = next.roles.length ? next.roles : null;
      if (!same([...next.permission_sets].sort(), [...key.permission_sets].sort()))
        body.permission_sets = next.permission_sets.length ? next.permission_sets : null;
      const expires = data.get('expires_at');
      if (expires !== (key.expires_at?.slice(0, 16) || '')) body.expires_at = expires ? utc(expires) : null;
      if (!Object.keys(body).length) return 'Nothing changed.';
      await change(key, body);
      return `Changed ${key.id}.`;
    });
    bindAccess(modal);
    const roles = $('[name=roles]', modal);
  }

  function replace(key) {
    const modal = dialog('Replace the secret of ' + key.id,
      `<p>The key keeps its id, budgets and history.</p>
      <label class="field">The old secret stops<select class="input" name="when">${options({now:'At once', later:'At a chosen time'}, 'now')}</select></label>
      <div class="choices-part" data-later><label class="field">Stops at (UTC)<input class="input" type="datetime-local" name="ends_at" required></label></div>`,
      'Replace secret', async data => {
        const asked = {page: location.hash, form: $('form', modal)};
        const body = {version: key.version};
        if (data.get('when') === 'later') body.old_secret_ends_at = utc(data.get('ends_at'));
        const answer = await api(`/keys/${encode(key.name)}/secret`, {method: 'POST', body});
        return issued(answer, asked, 'New secret of ' + key.id,
          () => { refresh(); notify('Replaced the secret of ' + key.id + '.'); },
          `Replaced the secret of ${key.id}.`);
      });
    const when = $('[name=when]', modal);
    when.onchange = () => show($('[data-later]', modal), when.value === 'later');
    when.onchange();
  }

  function revoke(key) {
    dialog('Revoke ' + key.id + '?',
      '<p>Every secret of this key stops for good, from its next request. This cannot be undone, and the name is never used again. Its budgets and history stay.</p>',
      'Revoke key', async () => {
        await api(`/keys/${encode(key.name)}/revoke`, {method: 'POST', body: {version: key.version}});
        return `Revoked ${key.id}.`;
      }, 'danger');
  }

  window.keys = Object.freeze({name, create, move, access, replace, revoke, fullAdmin, words});
})();
