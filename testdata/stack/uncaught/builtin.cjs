// An error thrown in a callback a built-in calls.
'use strict';
[1].map(() => { throw new RangeError('in callback'); });
