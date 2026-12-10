// `node:sea`: single executable applications. Kataan never runs as one, so
// `isSea()` is false and the asset getters throw as Node's do outside one.
(function () {
"use strict";
function notInSea() {
  var e = new Error("This API is only available in single executable applications");
  e.code = "ERR_NOT_IN_SINGLE_EXECUTABLE_APPLICATION";
  return e;
}
return {
  isSea: function isSea() { return false; },
  getAsset: function getAsset(key, encoding) { throw notInSea(); },
  getAssetAsBlob: function getAssetAsBlob(key, options) { throw notInSea(); },
  getRawAsset: function getRawAsset(key) { throw notInSea(); }
};
})
