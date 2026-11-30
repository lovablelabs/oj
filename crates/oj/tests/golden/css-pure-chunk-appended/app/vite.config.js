// tokens.js (a sheet alone) is reached by three lazy chunks, accent.js
// (its own sheet, importing tokens.js) by two of them, so each is a chunk
// of its own. The tokens chunk holds no JS, a pure CSS chunk: the build
// drops it. The accent chunk keeps the statement importing the tokens
// chunk as its code, so it is no pure chunk but a shared chunk with a
// sheet of its own: it stays, the statement becomes a comment, and its
// manifest row lists the tokens chunk's sheet and url() file after its
// own under `css` and `assets`; a.js and b.js list it under `imports`.
// The files are over no inline limit, so they are emitted.
export default { build: { manifest: true, assetsInlineLimit: 0 } };
