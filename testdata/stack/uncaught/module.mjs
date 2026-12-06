// A module's uncaught error: the caret is under the error's own first
// frame, as Node places it for a module.
export function f() { throw new TypeError('esm'); }
f();
