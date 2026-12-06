// readline over the process's stdin (a pipe): a question, then the
// remaining lines, then `close` at the end of the input. The test feeds
// "Ada\nline one\r\nline two\n\nlast" on stdin.
const readline = require('readline');

const rl = readline.createInterface({ input: process.stdin, output: process.stdout, terminal: false });
let n = 0;
rl.question('name? ', (answer) => {
  console.log('\nhello, ' + answer);
  rl.on('line', (line) => {
    n++;
    console.log(n + ': ' + JSON.stringify(line));
  });
});
rl.on('close', () => console.log('closed after', n, 'lines'));
