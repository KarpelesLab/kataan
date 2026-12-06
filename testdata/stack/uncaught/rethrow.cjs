// A rethrown error: the caret is under the throw that nothing caught.
'use strict';
function make() { return new Error('made'); }
const e = make();
function later() {
    throw e;
}
later();
