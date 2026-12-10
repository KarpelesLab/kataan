// basics.js with a 'newListener' listener on process first: its lazily
// loaded modules' bodies once outlived by compiled callers' call sites.
process.on("newListener", () => {});
require("./basics.js");
