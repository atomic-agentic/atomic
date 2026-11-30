// Copyright 2018-2026 the Deno authors. MIT license.

// atomic: node:wasi is left out of this runtime. Its path operations
// (path_symlink, path_link, path_rename, path_open) reached the file system
// through its own preopens rather than Deno's permission checks, so a
// script could create a link to anything. Constructing a WASI throws.

(function () {
class WASI {
  constructor() {
    throw new Error("atomic: node:wasi is not available in this runtime");
  }
}

return {
  default: { WASI },
  WASI,
};
})();
