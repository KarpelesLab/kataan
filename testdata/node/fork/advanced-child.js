// The forked side of advanced.js: echoes each message back, described.
process.on('message', (m) => {
  if (m === 'bye') {
    process.disconnect();
    return;
  }
  process.send({
    echo: m,
    kinds: Object.keys(m).map((k) => `${k}:${Object.prototype.toString.call(m[k])}`).join(' '),
    sharedKept: m.a === m.b,
  });
});
process.send({ ready: true, big: 2n ** 70n });
