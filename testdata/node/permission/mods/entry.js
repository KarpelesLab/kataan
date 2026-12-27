// The entry of cli.js's module-loading runs: what require and import may
// read under the grants cli.js gives.
const show = (e) => e.code === 'ERR_ACCESS_DENIED'
  ? e.code + ' ' + e.permission + ' ' + e.resource.split(__dirname).join('<mods>')
  : e.code;
for (const m of ['./b', './b.js', './data.json', './nope']) {
  try { console.log('require ' + m + ': ' + JSON.stringify(require(m))); } catch (e) { console.log('require ' + m + ': ' + show(e)); }
}
import('./e.mjs').then((m) => console.log('import ./e.mjs: ' + m.default), (e) => console.log('import ./e.mjs: ' + e.message));
