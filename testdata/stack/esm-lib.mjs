// The module `esm.mjs` imports.
export const h = () =>
  new Error('lib');
export class Box {
  open() {
    return new RangeError('box');
  }
}
export function boom() {
  const o = undefined;
  return o.missing;
}
