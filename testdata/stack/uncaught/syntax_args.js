// A call whose arguments are left open: V8 points at the last argument.
const f = (...a) => a;
console.log(f(1, "a" "b"));
