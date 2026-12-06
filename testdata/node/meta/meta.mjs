import path from 'node:path';
export function show() {
  console.log('filename', path.basename(import.meta.filename), import.meta.filename === new URL(import.meta.url).pathname);
  console.log('dirname', path.basename(import.meta.dirname), import.meta.dirname === path.dirname(import.meta.filename));
  console.log('resolve', import.meta.resolve('./x.mjs') === new URL('./x.mjs', import.meta.url).href);
  console.log('resolve-missing', import.meta.resolve('./missing.js').endsWith('/meta/missing.js'));
  console.log('resolve-builtin', import.meta.resolve('fs'), import.meta.resolve('node:path'));
  try { import.meta.resolve('no-such-package-xyz'); } catch (e) { console.log('resolve-error', e.code); }
}
