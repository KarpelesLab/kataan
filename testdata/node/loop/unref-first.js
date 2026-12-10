setTimeout(function () { console.log('never'); }, 30000).unref();
// (The script's first statement: before anything touched `process`.)
var iv = setInterval(function () { console.log('never'); }, 30000).unref();
console.log('end of script', iv.hasRef());
