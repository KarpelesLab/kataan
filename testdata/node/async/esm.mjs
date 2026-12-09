// The four modules from an ES module: named and default imports, and an
// AsyncLocalStorage store across top-level await.
import { AsyncLocalStorage, executionAsyncId } from 'node:async_hooks';
import asyncHooks from 'node:async_hooks';
import { channel, tracingChannel } from 'node:diagnostics_channel';
import { performance as perf, PerformanceObserver, createHistogram } from 'node:perf_hooks';
import { createTracing, getEnabledCategories } from 'node:trace_events';

console.log(asyncHooks.AsyncLocalStorage === AsyncLocalStorage, typeof executionAsyncId());
console.log(perf === globalThis.performance, typeof PerformanceObserver, typeof createHistogram);
console.log(typeof channel('esm').publish, typeof tracingChannel('esm').traceSync);
console.log(typeof createTracing, getEnabledCategories());

const als = new AsyncLocalStorage();
await als.run('tla', async () => {
  await new Promise((r) => setTimeout(r, 1));
  console.log('store after await in module', als.getStore());
});
console.log('store at module level', als.getStore());
