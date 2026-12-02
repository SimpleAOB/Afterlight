// Downloads Steam posters and screenshots for the mock UI's games into web/mock-art/
// (git-ignored). Run from the repo root: node docs/screenshots/fetch-art.mjs
import { mkdir, writeFile } from 'node:fs/promises';

const GAMES = {
  'Counter-Strike 2': 730,
  'Apex Legends': 1172470,
  'Helldivers 2': 553850,
  'Rocket League': 252950,
  'Deep Rock Galactic': 548430,
  'Elden Ring': 1245620,
  "Baldur's Gate 3": 1086940,
};
// Screenshots to skip at the start of a game's list (CS2's first two are logo-heavy promo shots).
const SKIP = { 730: 2 };
const CDN = 'https://shared.akamai.steamstatic.com/store_item_assets/steam/apps';
const OUT = 'web/mock-art';

async function get(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${r.status} ${url}`);
  return Buffer.from(await r.arrayBuffer());
}

const art = {};
for (const [name, id] of Object.entries(GAMES)) {
  await mkdir(`${OUT}/${id}`, { recursive: true });
  let poster;
  try { poster = await get(`${CDN}/${id}/library_600x900_2x.jpg`); } catch { poster = await get(`${CDN}/${id}/library_600x900.jpg`); }
  await writeFile(`${OUT}/${id}/poster.jpg`, poster);
  const info = await (await fetch(`https://store.steampowered.com/api/appdetails?appids=${id}&filters=screenshots`)).json();
  const shots = [];
  for (const [i, s] of (info[id]?.data?.screenshots || []).slice(SKIP[id] || 0, (SKIP[id] || 0) + 8).entries()) {
    await writeFile(`${OUT}/${id}/${i}.jpg`, await get(s.path_full));
    shots.push(`${id}/${i}.jpg`);
  }
  art[name] = { poster: `${id}/poster.jpg`, shots };
  console.log(name, shots.length, 'shots');
}
await writeFile(`${OUT}/art.json`, JSON.stringify(art, null, 2));
