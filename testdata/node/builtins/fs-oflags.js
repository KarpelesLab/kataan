// fs's `O_*` flags beyond the basic seven, as Linux numbers them (the test
// runs on Linux x86-64 only): their values, and `open` with each through
// the sync, callback, promise and stream forms.
'use strict';
const fs = require('fs');
const os = require('os');
const path = require('path');
const c = fs.constants;
const extra = ['O_NOCTTY', 'O_DIRECTORY', 'O_NOATIME', 'O_NOFOLLOW', 'O_SYNC', 'O_DSYNC', 'O_DIRECT', 'O_NONBLOCK'];
for (const k of extra) console.log(k, c[k], os.constants[k] === undefined, require('constants')[k] === c[k]);

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kt-oflags-'));
const file = path.join(dir, 'f.txt');
const link = path.join(dir, 'l.txt');
fs.writeFileSync(file, 'hello');
fs.symlinkSync(file, link);
const code = (f) => { try { f(); return 'ok'; } catch (e) { return e.code; } };

// O_DIRECTORY: a directory opens, a file does not.
console.log('dir O_DIRECTORY', code(() => fs.closeSync(fs.openSync(dir, c.O_RDONLY | c.O_DIRECTORY))));
console.log('file O_DIRECTORY', code(() => fs.openSync(file, c.O_RDONLY | c.O_DIRECTORY)));
// O_NOFOLLOW: a symlink is refused, the file itself opens.
console.log('link O_NOFOLLOW', code(() => fs.openSync(link, c.O_RDONLY | c.O_NOFOLLOW)));
console.log('file O_NOFOLLOW', code(() => fs.closeSync(fs.openSync(file, c.O_RDONLY | c.O_NOFOLLOW))));
// O_SYNC / O_DSYNC / O_NONBLOCK / O_NOCTTY write and read as usual.
const fd = fs.openSync(file, c.O_WRONLY | c.O_APPEND | c.O_SYNC | c.O_DSYNC | c.O_NONBLOCK | c.O_NOCTTY);
fs.writeSync(fd, ' world');
fs.closeSync(fd);
console.log('sync append', fs.readFileSync(file, 'utf8'));

fs.open(link, c.O_RDONLY | c.O_NOFOLLOW, (err) => {
  console.log('callback O_NOFOLLOW', err && err.code, err && err.syscall);
  fs.promises.open(dir, c.O_RDONLY | c.O_DIRECTORY).then(async (fh) => {
    console.log('promise O_DIRECTORY', typeof fh.fd);
    await fh.close();
    await fs.promises.open(file, c.O_RDONLY | c.O_DIRECTORY).catch((e) => console.log('promise file O_DIRECTORY', e.code));
    const ws = fs.createWriteStream(file, { flags: c.O_WRONLY | c.O_TRUNC | c.O_SYNC });
    ws.end('streamed', () => {
      const rs = fs.createReadStream(link, { flags: c.O_RDONLY | c.O_NOFOLLOW });
      rs.on('error', (e) => {
        console.log('read stream O_NOFOLLOW', e.code);
        fs.createReadStream(file, { flags: c.O_RDONLY | c.O_NONBLOCK, encoding: 'utf8' }).on('data', (d) => {
          console.log('read stream', d);
          fs.rmSync(dir, { recursive: true });
        });
      });
    });
  });
});
