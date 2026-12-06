// An engine-thrown error: the caret is under the faulting expression.
'use strict';
const o = null;
function read() { return  o.x; }
read();
