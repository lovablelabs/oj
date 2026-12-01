// src/big.png
var big_default = "https://cdn.example.com/assets/big-HASH.png?host=js:entry.js&ssr=true";
// src/note.txt?url
var note_default = "/app/assets/note-HASH.txt";
// ../pub.png
var pub_default = "https://cdn.example.com/public/pub.png?host=js:entry.js&ssr=true";
// src/entry-server.js
function render() {
	return `<img src="${big_default}"><a href="${note_default}">note</a><img src="${pub_default}">`;
}
export { render };
