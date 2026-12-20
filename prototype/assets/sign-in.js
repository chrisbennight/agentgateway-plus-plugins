// Applies the theme from ?theme= or the operating system, as the dashboard does.
(() => {
  const params = new URLSearchParams(location.search);
  const stored = localStorage.getItem('agw-theme');
  const choice = params.get('theme') || stored || 'system';
  const dark = choice === 'dark' || (choice === 'system' && matchMedia('(prefers-color-scheme: dark)').matches);
  document.documentElement.dataset.theme = dark ? 'dark' : 'light';
  const link = document.getElementById('signin-link');
  if (params.get('theme')) link.href = `index.html?theme=${encodeURIComponent(params.get('theme'))}#/overview`;
})();
