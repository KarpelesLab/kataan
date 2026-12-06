// The forked side of parent.js.
const mode = process.argv[2];
if (mode === 'echo') {
  process.on('message', (m) => {
    process.send({ got: m, n: m.n });
  });
  process.on('disconnect', () => {
    // Without the channel nothing keeps this child alive.
  });
  process.send({ ready: true });
} else if (mode === 'exit') {
  process.send({ bye: 'now' }, () => {
    process.exitCode = 4;
  });
} else if (mode === 'info') {
  process.send({
    args: process.argv.slice(2),
    connected: process.connected,
    send: typeof process.send,
    channel: typeof process.channel,
    env: typeof process.env.NODE_CHANNEL_FD === 'string' || typeof process.env.KATAAN_IPC === 'string',
  });
  process.disconnect();
  console.log('child after disconnect', process.connected);
}
