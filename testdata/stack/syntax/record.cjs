// Records `cases.txt.expected` (`node record.cjs > cases.txt.expected`,
// Node 22): each line of `cases.txt` (a script; `\n` stands for a line
// break) compiled as a script, printed as `source<TAB>message<TAB>where`,
// `where` being the report's `file:line` head, the caret's column (-1: no
// caret, at the end of the input) and the number of carets.
'use strict';
const vm = require('vm');
const fs = require('fs');
const path = require('path');
const text = fs.readFileSync(path.join(__dirname, 'cases.txt'), 'utf8');
for (const line of text.split('\n')) {
  if (!line) continue;
  const src = line.replace(/\\n/g, '\n');
  try {
    new vm.Script(src, { filename: 'f' });
    console.log(line + '\t(ok)');
  } catch (e) {
    const lines = String(e.stack).split('\n');
    const caret = lines[2] || '';
    const col = caret.indexOf('^');
    const len = (caret.match(/\^+/) || [''])[0].length;
    console.log(line + '\t' + e.message + '\t' + lines[0] + ':' + col + '+' + len);
  }
}
