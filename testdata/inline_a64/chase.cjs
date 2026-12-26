'use strict';
// Pointer-chasing loops (`while (q.link) q = q.link`), which compiled code
// steps along while the next object has the layout the read settled on:
// chains ending in `null`, `undefined`, `false`, `0`, `''`, a Number and a
// string, a node of another layout or with an inherited getter part-way,
// a proxy, a frozen node, chains grown and cut between walks, collections
// moving the nodes between walks, the loop inside an inlined method, and a
// throw from the walk's last read.
class Node { constructor(link, id) { this.link = link; this.id = id; } }
function last(q) { while (q.link) q = q.link; return q; }
function chain(n, end) {
  let head = new Node(end, 0);
  for (let i = 1; i < n; i++) head = new Node(head, i);
  return head;
}
let total = 0;
for (let r = 0; r < 300; r++) total += last(chain(40, null)).id;
console.log('null end', total);
for (const end of [undefined, false, 0, '', 7, 'tail', NaN]) {
  let s = '';
  for (let r = 0; r < 100; r++) {
    const q = last(chain(20, end));
    if (r === 99) s = typeof q + ' ' + (q instanceof Node ? q.id : String(q));
  }
  console.log('end', String(end), s);
}

function mixed(n) {
  let t = 0;
  for (let r = 0; r < n; r++) {
    const tail = chain(10, null);
    let mid;
    if (r % 3 === 0) mid = { link: tail, id: -1, extra: 1 };
    else if (r % 3 === 1) mid = Object.create({ get link() { return tail; } });
    else mid = new Node(tail, -2);
    let head = mid;
    for (let i = 0; i < 10; i++) head = new Node(head, 100 + i);
    t += last(head).id + (r % 3 === 1 ? 1000 : 0);
  }
  return t;
}
console.log('mixed', mixed(300));

function proxied(n) {
  let t = 0;
  for (let r = 0; r < n; r++) {
    const tail = chain(5, null);
    const p = new Proxy(new Node(tail, -5), {});
    let head = r & 1 ? p : new Node(tail, -6);
    for (let i = 0; i < 5; i++) head = new Node(head, i);
    t += last(head).id;
  }
  return t;
}
console.log('proxied', proxied(300));

function frozen(n) {
  let t = 0;
  for (let r = 0; r < n; r++) {
    let head = chain(8, null);
    if (r & 1) Object.freeze(head.link.link);
    t += last(head).id;
  }
  return t;
}
console.log('frozen', frozen(300));

function grown(n) {
  const head = new Node(null, 0);
  let t = 0;
  const keep = [];
  for (let r = 0; r < n; r++) {
    const end = last(head);
    end.link = new Node(null, r + 1);
    if (r % 50 === 49) head.link.link = null;
    for (let k = 0; k < 20; k++) keep.push({ k });
    if (keep.length > 5000) keep.length = 0;
    t += last(head).id;
  }
  return t;
}
console.log('grown', grown(2000));

class Queue {
  constructor() { this.head = null; }
  add(p) {
    p.link = null;
    if (!this.head) { this.head = p; return; }
    let q = this.head;
    while (q.link) q = q.link;
    q.link = p;
  }
  take() { const p = this.head; if (p) this.head = p.link; return p; }
}
function queues(n) {
  const qs = [new Queue(), new Queue(), new Queue()];
  for (let i = 0; i < 30; i++) qs[i % 3].add(new Node(null, i));
  let t = 0;
  for (let i = 0; i < n; i++) {
    const p = qs[i % 3].take();
    t += p.id;
    qs[(i + 1) % 3].add(p);
  }
  return t;
}
console.log('queues', queues(20000));

function throwing() {
  const head = chain(30, null);
  let q = head;
  for (let i = 0; i < 29; i++) q = q.link;
  Object.defineProperty(q, 'link', { get() { throw new RangeError('end of chain'); } });
  for (let r = 0; r < 3; r++) {
    try {
      last(head);
    } catch (e) {
      console.log(e.name, e.message, e.stack.split('\n')[2].trim().split(' ')[1]);
    }
  }
}
throwing();
