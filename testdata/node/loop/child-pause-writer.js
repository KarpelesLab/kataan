// Writes argv[2] bytes to stdout in 64 KiB chunks, then 'done' to stderr
// (see child-pause.js).
const total = Number(process.argv[2]);
const chunk = Buffer.alloc(64 * 1024, 120);
let left = total;
function more() {
  while (left > 0) {
    left -= chunk.length;
    if (!process.stdout.write(chunk)) {
      process.stdout.once('drain', more);
      return;
    }
  }
  process.stderr.write('done\n');
}
more();
