// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim
//
// require() of an ES module under a module customization hook.
//
// Once any resolve hook is registered (`Module.registerHooks`; Vite's module
// runner registers one for its import.meta.resolve, so every plugin that opens
// the app's own dev server during a build has one), deno_node marks each file
// a hook resolved and compiles such a file, when it is an ES module, through
// deno_core's import-with-source path (op_import_sync_with_source). That path
// instantiates the module without loading its imports, so requiring an
// ES-module package that has imports of its own fails to link ("Cannot resolve
// module \"./x.js\" from ..."): a CommonJS dependency requiring an ESM-only one
// (sanitize-html requiring htmlparser2) breaks as soon as a hook exists.
//
// Without a load hook's source, the file's own text is what that path would
// compile, so such a require loads the file by its URL instead, the way a
// required .mjs file loads (loadESMFromCJS without source, op_import_sync,
// which loads the whole graph). A file whose format is undecided (no package
// type) keeps Node's order: compiled as CommonJS first, as an ES module when
// that fails on ES-module syntax. A load hook's own source (sourceFromHook)
// keeps the original path, as only it can honour the hook's text.
import Module from "node:module";

const loadEsModule = Module._extensions[".mjs"];
const compile = Module.prototype._compile;
// Node's isEsmSyntaxError: the CommonJS compile errors that mean "an ES module".
const ESM_SYNTAX_ERROR =
  /Cannot use import statement outside a module|Unexpected token 'export'|Cannot use 'import\.meta' outside a module|await is only valid in async functions and the top level bodies of modules/;

if (typeof loadEsModule === "function" && typeof compile === "function") {
  Module.prototype._compile = function (content, filename, format, sourceFromHook = false) {
    if (!sourceFromHook) {
      if (format === "module") return loadEsModule(this, filename);
      if (format !== "commonjs") {
        try {
          return compile.call(this, content, filename, "commonjs", false);
        } catch (e) {
          if (e instanceof SyntaxError && ESM_SYNTAX_ERROR.test(e.message)) {
            return loadEsModule(this, filename);
          }
          throw e;
        }
      }
    }
    return compile.call(this, content, filename, format, sourceFromHook);
  };
}
