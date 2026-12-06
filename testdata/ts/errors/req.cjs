for (const f of ['./syntax.ts', './app.tsx']) {
  try { require(f); } catch (e) { console.log(e.name, /(syntax\.ts:4:6|\.tsx files)/.test(e.message)); }
}
