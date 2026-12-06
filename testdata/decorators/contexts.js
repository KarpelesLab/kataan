const out = [];
const d = (t) => (v, c) => { out.push(t + ':' + c.kind); };
// inside eval, function, arrow, generator, async
eval("@d('eval') class A { @d('eval') m() {} }");
(function () { let x = 'fn'; @d(x) class B { @d(x) f = 1; } new B(); })();
(() => { @d('arrow') class C {} })();
function* g() { const t = yield 1; @d(t) class D { @d(t) accessor a; } }
const it = g(); it.next(); it.next('gen');
(async () => { const t = await 'async'; @d(t) class E { @d(t) static m() {} } out.push('async done'); console.log(out.join(' ')); })();
// sloppy-mode class decorator expression
@(undeclaredGlobal = d('sloppy')) class F {}
out.push(typeof undeclaredGlobal);
// decorator closure capturing loop variable
for (let i = 0; i < 2; i++) { @((c) => { c.i = i; }) class G {} out.push('G' + i); }
void 0;
