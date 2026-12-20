// Generates the Intaglio seal, favicon and guilloche band as plain SVG.
//
// The engraving is mathematics, not a traced picture: each strand is a closed
// curve sampled at fixed steps and written with two decimal places, so the
// output is small, exact and identical on every run. Run it after changing a
// constant below:
//
//   node docs/design-system/tools/engraving.mjs
//
// It writes the files to docs/design-system/logo/ and copies the ones the
// prototype uses into prototype/assets/.
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const logoDir = join(here, '..', 'logo');
const assetDir = join(here, '..', '..', '..', 'prototype', 'assets');

const INK = { light: '#33358A', dark: '#A9ABF2' };
const fmt = (n) => (Math.round(n * 100) / 100).toString();

// One closed polar curve: radius = mid + amp * sin(lobes * t + phase).
function rosetteStrand(cx, cy, mid, amp, lobes, phase, steps = 480) {
  let d = '';
  for (let i = 0; i <= steps; i += 1) {
    const t = (i / steps) * Math.PI * 2;
    const r = mid + amp * Math.sin(lobes * t + phase);
    const x = cx + r * Math.cos(t);
    const y = cy + r * Math.sin(t);
    d += `${i === 0 ? 'M' : 'L'}${fmt(x)} ${fmt(y)}`;
  }
  return `${d}Z`;
}

// The rosette: two families of strands with different lobe counts, so the
// lines cross into the woven mesh of a banknote seal.
function rosette(cx, cy, inner, outer, strandWidth) {
  const mid = (inner + outer) / 2;
  const amp = (outer - inner) / 2;
  const paths = [];
  const families = [
    { lobes: 18, strands: 6, amp: amp },
    { lobes: 11, strands: 4, amp: amp * 0.62 },
  ];
  for (const fam of families) {
    for (let k = 0; k < fam.strands; k += 1) {
      // Spread the strands evenly across one lobe so they interleave.
      const phase = (k / fam.strands) * Math.PI * 2;
      paths.push(rosetteStrand(cx, cy, mid, fam.amp, fam.lobes, phase));
    }
  }
  return `<g fill="none" stroke-width="${strandWidth}" stroke-linejoin="round">${paths
    .map((d) => `<path d="${d}"/>`)
    .join('')}</g>`;
}

// The plug and keyhole from docs/artwork/symbol.svg, unchanged in shape,
// drawn in one colour. The source symbol sits in a 64-unit box.
function plug(maskId) {
  return `<defs><mask id="${maskId}"><rect width="64" height="64" fill="#fff"/><circle cx="32" cy="30" r="5" fill="#000"/><path d="M29.6 32.5h4.8l1.6 8.5h-8z" fill="#000"/></mask></defs>`
    + '<rect x="20" y="5" width="6" height="18" rx="3"/>'
    + '<rect x="38" y="5" width="6" height="18" rx="3"/>'
    + '<rect x="29" y="44" width="6" height="15" rx="3"/>'
    + `<path mask="url(#${maskId})" d="M14 23a3 3 0 0 1 3-3h30a3 3 0 0 1 3 3v9a18 16 0 0 1-36 0z"/>`;
}

function seal(theme) {
  const ink = INK[theme];
  const id = `keyhole-${theme}`;
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128" width="128" height="128" role="img" aria-labelledby="t">
<title id="t">agentgateway-plus-plugins seal: a plug with a keyhole inside an engraved rosette</title>
<g stroke="${ink}">${rosette(64, 64, 41, 62, 0.45)}<circle cx="64" cy="64" r="38.5" fill="none" stroke-width="1.1"/><circle cx="64" cy="64" r="63.2" fill="none" stroke-width="0.6"/></g>
<g fill="${ink}" transform="translate(34.4 34.4) scale(0.925)">${plug(id)}</g>
</svg>
`;
}

// The small mark: a plain ring replaces the rosette, which would turn to mush
// below about 48 pixels.
function ring(theme) {
  const ink = INK[theme];
  const id = `keyhole-ring-${theme}`;
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" width="64" height="64" role="img" aria-labelledby="t">
<title id="t">agentgateway-plus-plugins mark: a plug with a keyhole inside a ring</title>
<circle cx="32" cy="32" r="29" fill="none" stroke="${ink}" stroke-width="4"/>
<g fill="${ink}" transform="translate(13.5 13) scale(0.58)">${plug(id)}</g>
</svg>
`;
}

// The favicon follows the browser's colour scheme with a media query inside the
// SVG, so one file works on light and dark tabs.
function favicon() {
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" width="64" height="64">
<style>.r{fill:none;stroke:${INK.light}}.p{fill:${INK.light}}@media (prefers-color-scheme:dark){.r{stroke:${INK.dark}}.p{fill:${INK.dark}}}</style>
<circle class="r" cx="32" cy="32" r="29" stroke-width="5"/>
<g class="p" transform="translate(13.5 13) scale(0.58)">${plug('keyhole-favicon')}</g>
</svg>
`;
}

// The band: a seamless tile. Every strand completes whole periods across the
// tile width, so tiles join without a seam when repeated horizontally.
function band(theme) {
  const ink = INK[theme];
  const W = 160;
  const H = 28;
  const mid = H / 2;
  const strands = [];
  const sample = (fn) => {
    let d = '';
    for (let x = 0; x <= W; x += 1) d += `${x === 0 ? 'M' : 'L'}${fmt(x)} ${fmt(fn(x))}`;
    return d;
  };
  const k1 = (2 * Math.PI) / 80; // two waves per tile
  const k2 = (2 * Math.PI) / 160; // one slow envelope per tile
  for (let i = 0; i < 9; i += 1) {
    const p = (i / 9) * Math.PI * 2;
    strands.push(sample((x) => mid + 12 * Math.sin(k1 * x + p) * (0.55 + 0.45 * Math.cos(k2 * 2 * x))));
  }
  for (let i = 0; i < 6; i += 1) {
    const p = (i / 6) * Math.PI * 2;
    strands.push(sample((x) => mid + 9 * Math.sin(k1 * 1.5 * x + p)));
  }
  const width = theme === 'dark' ? 0.4 : 0.45;
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${W} ${H}" width="${W}" height="${H}" aria-hidden="true">
<g fill="none" stroke="${ink}" stroke-width="${width}">${strands.map((d) => `<path d="${d}"/>`).join('')}</g>
<path d="M0 0.5H${W}M0 ${H - 0.5}H${W}" stroke="${ink}" stroke-width="0.8"/>
</svg>
`;
}

const outputs = {
  [join(logoDir, 'seal.svg')]: seal('light'),
  [join(logoDir, 'seal-dark.svg')]: seal('dark'),
  [join(logoDir, 'mark.svg')]: ring('light'),
  [join(logoDir, 'mark-dark.svg')]: ring('dark'),
  [join(logoDir, 'favicon.svg')]: favicon(),
  [join(logoDir, 'guilloche-band.svg')]: band('light'),
  [join(logoDir, 'guilloche-band-dark.svg')]: band('dark'),
  [join(assetDir, 'seal.svg')]: seal('light'),
  [join(assetDir, 'seal-dark.svg')]: seal('dark'),
  [join(assetDir, 'favicon.svg')]: favicon(),
  [join(assetDir, 'guilloche-band.svg')]: band('light'),
  [join(assetDir, 'guilloche-band-dark.svg')]: band('dark'),
};

for (const [path, svg] of Object.entries(outputs)) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, svg);
  console.log(`wrote ${path} (${svg.length} bytes)`);
}
