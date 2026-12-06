// Runs one WASI command through `node:wasi` (tests/wasi_node.rs):
//   kataan run node_driver.mjs FILE.wasm ROOT|- ARGS_JSON ENV_JSON
// ROOT is preopened as `/` ("-" for none). The guest's exit code becomes the
// process's.
import { WASI } from 'node:wasi';
import { readFileSync } from 'node:fs';

const [file, root, args, env] = process.argv.slice(2);
const wasi = new WASI({
  version: 'preview1',
  args: JSON.parse(args),
  env: JSON.parse(env),
  preopens: root === '-' ? {} : { '/': root },
});
const { instance } = await WebAssembly.instantiate(readFileSync(file), wasi.getImportObject());
process.exitCode = wasi.start(instance);
