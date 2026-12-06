// An uncaught error: printed on stderr as Node prints it (the source line
// and a caret, then the stack), exit code 1.
'use strict';
function check(what) {
  if (what === 'input')
  throw new Error(`bad ${what}`);
}
function run() {
  check('input');
}
run();
