// Switch dispatch (original): a tiny stack-machine interpreter whose inner
// loop is a dense integer `switch`, a string-keyed `switch` classifier, and a
// sparse integer `switch`.
const ROUNDS = typeof SW_ROUNDS === 'number' ? SW_ROUNDS : 20000;

// opcodes: 0 push imm, 1 add, 2 sub, 3 mul-mod, 4 dup, 5 swap, 6 jump-if-positive, 7 dec, 8 pop, 9 halt
const prog = [0, 300, 7, 4, 0, 7, 3, 4, 1, 0, 5, 2, 5, 5, 8, 4, 6, 9];
function run(code, seed) {
  const st = new Array(16).fill(0);
  let sp = 0, pc = 0, acc = seed, steps = 0;
  for (;;) {
    const op = code[pc++];
    steps++;
    switch (op) {
      case 0: st[sp++] = code[pc++]; break;
      case 1: { const b = st[--sp]; st[sp - 1] = (st[sp - 1] + b) | 0; break; }
      case 2: { const b = st[--sp]; st[sp - 1] = (st[sp - 1] - b) | 0; break; }
      case 3: { const b = st[--sp]; st[sp - 1] = Math.imul(st[sp - 1], b) % 65521; break; }
      case 4: st[sp] = st[sp - 1]; sp++; break;
      case 5: { const t = st[sp - 1]; st[sp - 1] = st[sp - 2]; st[sp - 2] = t; break; }
      case 6: if (st[--sp] > 0) pc = 2; break;
      case 7: st[sp - 1] = st[sp - 1] - 1; acc = (acc + st[sp - 1]) | 0; break;
      case 8: acc = (acc ^ st[--sp]) | 0; break;
      case 9: return (acc + steps + sp) | 0;
      default: throw new Error('bad op ' + op);
    }
  }
}

const words = ['let', 'const', 'if', 'else', 'while', 'for', 'return', 'x', 'y', 'function', 'class', 'zz'];
function classify(w) {
  switch (w) {
    case 'let': case 'const': return 1;
    case 'if': case 'else': return 2;
    case 'while': case 'for': return 3;
    case 'return': return 4;
    case 'function': case 'class': return 5;
    default: return 0;
  }
}

function sparse(n) {
  switch (n & 63) {
    case 1: return 3; case 5: return 7; case 9: return 11; case 17: return 13;
    case 33: return 17; case 40: return 19; case 63: return 23; default: return 1;
  }
}

let total = 0;
for (let r = 0; r < ROUNDS; r++) total = (total + run(prog, r)) | 0;
let cls = 0;
for (let i = 0; i < ROUNDS * 2000; i++) cls += classify(words[i % words.length]);
let sp = 0;
for (let i = 0; i < ROUNDS * 3000; i++) sp += sparse(i);
console.log(total, cls, sp);
