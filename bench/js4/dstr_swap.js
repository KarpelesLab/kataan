// Array-destructuring swaps (original): in-place reversals, a bubble pass,
// a Fibonacci pair rotation and a three-way rotation, all via `[a, b] = [b, a]`.
const N = typeof DS_N === 'number' ? DS_N : 8000;

const arr = [];
for (let i = 0; i < 1000; i++) arr.push((i * 7919) % 1000);

function reverse(a) {
  for (let i = 0, j = a.length - 1; i < j; i++, j--) [a[i], a[j]] = [a[j], a[i]];
}
function bubblePass(a) {
  let swaps = 0;
  for (let i = 1; i < a.length; i++) if (a[i - 1] > a[i]) { [a[i - 1], a[i]] = [a[i], a[i - 1]]; swaps++; }
  return swaps;
}
function fibPair(n) {
  let a = 0, b = 1;
  for (let i = 0; i < n; i++) [a, b] = [b, (a + b) % 1000003];
  return a;
}
function rot3(n) {
  let x = 1, y = 2, z = 3;
  for (let i = 0; i < n; i++) [x, y, z] = [y, z, (x + i) & 1023];
  return x * 1000000 + y * 1000 + z;
}

let chk = 0;
for (let r = 0; r < N; r++) {
  reverse(arr);
  chk = (chk + bubblePass(arr) + arr[r % 1000]) | 0;
  chk = (chk + fibPair(2000) + rot3(2000)) | 0;
}
console.log(chk, arr.slice(0, 5).join(','));
