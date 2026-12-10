// The global `performance` makes PerformanceMark / PerformanceMeasure
// entries before node:perf_hooks is required — recorded from Node 22.13.
const m = performance.mark('start', { detail: { step: 1 } });
console.log(m.constructor.name, m instanceof PerformanceMark, m instanceof PerformanceEntry);
console.log(m.name, m.entryType, typeof m.startTime, m.duration, m.detail);
console.log(Object.prototype.toString.call(m), Object.keys(m).length);
performance.mark('end');
const ms = performance.measure('span', 'start', 'end');
console.log(ms.constructor.name, ms instanceof PerformanceMeasure, ms.name, ms.entryType, ms.duration >= 0);
const plain = performance.measure('whole');
console.log(plain.constructor.name, plain.startTime);
console.log(performance.getEntries().map((e) => e.constructor.name + ':' + e.name).join(' '));
console.log(performance.getEntriesByType('mark').length, performance.getEntriesByName('span')[0] === ms);
try { performance.measure('bad', 'missing'); } catch (e) { console.log(e.name, e.message); }
try { performance.mark(); } catch (e) { console.log(e.code); }
const { performance: hooksPerf, PerformanceMark: PM } = require('perf_hooks');
console.log(hooksPerf === performance, PM === PerformanceMark, Object.getPrototypeOf(performance).constructor.name);
console.log(Object.hasOwn(performance, 'mark'), typeof performance.mark, performance.mark.name, performance.mark.length);
performance.clearMarks();
console.log(performance.getEntriesByType('mark').length, performance.getEntriesByType('measure').length);
