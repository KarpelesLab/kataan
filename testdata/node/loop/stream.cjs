// Prints a line, then waits for one on stdin (the test answers only after
// it has read the first line, so buffered output would deadlock).
console.log('ready');
process.stdin.setEncoding('utf8');
let buf = '';
process.stdin.on('data', (c) => {
  buf += c;
  if (buf.includes('\n')) {
    console.log('got ' + buf.trim());
    process.stdin.pause();
    process.exit(0);
  }
});
