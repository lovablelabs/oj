// A stylesheet-only module two lazy chunks share is a chunk of its own
// holding no JS, a pure CSS chunk: the build drops it, and the chunks that
// imported it take over its sheet and the file the sheet names by url(),
// which their manifest rows list under `css` and `assets`. The file is
// over no inline limit, so it is emitted.
export default { build: { manifest: true, assetsInlineLimit: 0 } };
