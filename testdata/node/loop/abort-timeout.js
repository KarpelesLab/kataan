// AbortSignal.timeout's timer is unref'd: it aborts while something else
// keeps the loop alive, and the process exits without waiting for one alone.
process.on('exit', (code) => console.log('exit', code));
const first = AbortSignal.timeout(5);
first.addEventListener('abort', () => {
  console.log('first aborted', first.reason.name, first.reason.message);
});
const t = setTimeout(() => {
  console.log('keeper fired', first.aborted);
  const lone = AbortSignal.timeout(10000);
  lone.onabort = () => console.log('lone aborted (should not happen)');
  console.log('lone', lone.aborted);
}, 50);
console.log('start', first.aborted, typeof t);
