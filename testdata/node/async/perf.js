// node:perf_hooks: the performance timeline (marks, measures, getEntries,
// observers, timerify), histograms and event-loop utilization, by shape:
// no timing value is printed.
const ph = require('perf_hooks');
const util = require('util');
console.log(ph.performance === performance, ph.Performance === performance.constructor);
console.log(Object.keys(ph.constants), ph.constants);
console.log(Object.getOwnPropertyNames(ph.Performance.prototype).sort().join());
console.log(Object.getOwnPropertyNames(ph.PerformanceEntry.prototype).sort().join());
console.log(Object.getOwnPropertyNames(ph.PerformanceMark.prototype).sort().join());
console.log(Object.getOwnPropertyNames(ph.PerformanceMeasure.prototype).sort().join());
console.log(Object.getOwnPropertyNames(ph.PerformanceObserver.prototype).sort().join());
console.log(Object.getOwnPropertyNames(ph.PerformanceObserver).sort().join(), ph.PerformanceObserver.supportedEntryTypes);
console.log(Object.getOwnPropertyNames(ph.PerformanceObserverEntryList.prototype).sort().join());
const m = performance.mark('a', { detail: { x: 1 } });
console.log(m.constructor.name, m.name, m.entryType, typeof m.startTime, m.duration, m.detail, Object.keys(m));
console.log(Object.keys(m.toJSON()));
const m2 = new ph.PerformanceMark('b', { startTime: 5 });
console.log(m2.startTime, performance.getEntriesByName('b').length);
performance.mark('c');
const ms = performance.measure('a-to-c', 'a', 'c');
console.log(ms.constructor.name, ms.entryType, ms.name, typeof ms.duration, ms.detail);
const ms2 = performance.measure('opt', { start: 'a', detail: 'd' });
console.log(ms2.detail, ms2.startTime === m.startTime);
const ms3 = performance.measure('plain');
console.log(ms3.startTime);
console.log(performance.getEntries().map((e) => e.name + ':' + e.entryType).join(','));
console.log(performance.getEntriesByType('mark').map((e) => e.name).join(','));
performance.clearMarks('a');
console.log(performance.getEntriesByType('mark').map((e) => e.name).join(','));
performance.clearMeasures();
console.log(performance.getEntries().map((e) => e.name).join(','));
performance.clearMarks();
console.log(performance.getEntries().length);
try { performance.measure('x', 'nope'); } catch (e) { console.log(e.name, e.code, e.message); }
try { new ph.PerformanceEntry(); } catch (e) { console.log(e.name, e.code, e.message); }
try { performance.mark(); } catch (e) { console.log(e.name, e.code, e.message); }
const f = performance.timerify(function foo(a) { return a * 2; });
console.log(f.name, f.length, f(21));
const h = ph.createHistogram();
console.log(h.constructor.name, Object.getOwnPropertyNames(Object.getPrototypeOf(h)).sort().join());
console.log(Object.getOwnPropertyNames(Object.getPrototypeOf(Object.getPrototypeOf(h))).sort().join());
console.log(h.min, h.max, h.mean, h.stddev, h.count, h.exceeds, [...h.percentiles], h.percentile(50));
h.record(1); h.record(2); h.record(3); h.record(100);
console.log(h.min, h.max, h.mean, h.stddev, h.count, h.percentile(50), h.percentile(99), JSON.stringify([...h.percentiles]), h.minBigInt, h.countBigInt);
const h2 = ph.createHistogram(); h2.record(5); h.add(h2); console.log(h.count, h.max);
h.reset(); console.log(h.count, h.min, h.max, h.mean);
try { h.record(0); } catch (e) { console.log(e.name, e.code, e.message); }
try { h.percentile(0); } catch (e) { console.log(e.name, e.code, e.message); }
const eld = ph.monitorEventLoopDelay({ resolution: 10 });
console.log(eld.constructor.name, Object.getOwnPropertyNames(Object.getPrototypeOf(eld)).sort().join());
console.log(eld.enable(), eld.enable(), eld.disable(), eld.disable());
const elu = performance.eventLoopUtilization();
console.log(Object.keys(elu), typeof elu.idle);
const elu2 = performance.eventLoopUtilization(elu);
console.log(Object.keys(elu2));
console.log(typeof performance.timeOrigin, typeof performance.nodeTiming, performance.nodeTiming && performance.nodeTiming.constructor.name);
console.log(Object.keys(performance.toJSON()));
const obs = new ph.PerformanceObserver((list, o) => {
  console.log('observed', list.getEntries().map((e) => e.name).join(','), list.getEntriesByType('mark').length, list.getEntriesByName('o1').length, o === obs);
  o.disconnect();
});
obs.observe({ entryTypes: ['mark', 'measure'] });
performance.mark('o1'); performance.mark('o2');
performance.measure('o3', 'o1', 'o2');
console.log('sync after marks');
try { obs.observe({}); } catch (e) { console.log(e.name, e.code, e.message); }
const obs2 = new ph.PerformanceObserver((list) => console.log('fn', list.getEntries().map(e => e.name + ':' + e.entryType).join(',')));
obs2.observe({ type: 'function' });
const tf = performance.timerify(function bar() { return 1; });
tf();
setImmediate(() => { obs2.disconnect(); console.log(util.inspect(ph.constants)); histograms(); });
console.log(typeof performance.markResourceTiming, typeof performance.now());

// HdrHistogram buckets above 2048 (three significant digits), toJSON, and
// an event-loop delay monitor's shape after it sampled a few ticks.
function histograms() {
  const h = ph.createHistogram();
  for (const v of [1500, 2047, 2048, 2049, 4097, 12345, 999999, 1e9, 123456789]) h.record(v);
  console.log(h.min, h.max, h.count, h.mean, h.stddev);
  console.log(JSON.stringify([...h.percentiles]));
  console.log([1, 10, 25, 50, 75, 90, 99, 100].map((p) => h.percentile(p)).join(','));
  console.log(JSON.stringify(h.toJSON()));
  h.recordDelta();
  h.recordDelta();
  console.log('recordDelta counted', h.count);
  const h1 = ph.createHistogram({ figures: 1 });
  for (const v of [7, 70, 700, 7000]) h1.record(v);
  console.log('figures 1', h1.min, h1.max, JSON.stringify([...h1.percentiles]));
  try { ph.createHistogram({ figures: 6 }); } catch (e) { console.log(e.name, e.code); }
  try { ph.monitorEventLoopDelay({ resolution: 0 }); } catch (e) { console.log(e.name, e.code); }
  const eld = ph.monitorEventLoopDelay({ resolution: 1 });
  eld.enable();
  let n = 0;
  const spin = () => {
    if (++n < 30) return setTimeout(spin, 2);
    eld.disable();
    console.log('eld samples', eld.count > 0, eld.min >= 1, eld.max >= eld.min,
      eld.mean > 0, eld.stddev >= 0, eld.percentile(50) >= eld.min, typeof eld.exceeds);
    const elu = performance.eventLoopUtilization();
    console.log('elu', elu.idle >= 0, elu.active >= 0, elu.utilization >= 0 && elu.utilization <= 1);
    const d = performance.eventLoopUtilization(elu);
    console.log('elu delta', Object.keys(d).join(','));
    console.log('loopStart set', performance.nodeTiming.loopStart > 0);
  };
  spin();
}
