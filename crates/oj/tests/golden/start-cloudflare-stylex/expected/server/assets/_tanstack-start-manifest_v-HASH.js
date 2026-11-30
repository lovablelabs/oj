// \0tanstack-start-manifest:v
var tsrStartManifest = () => ({ routes: {
	__root__: {
		filePath: "/ROOT/src/routes/__root.tsx",
		children: [
			"/",
			"/about",
			"/notes"
		],
		css: ["/assets/index-HASH.css"],
		preloads: ["/assets/index-HASH.js"],
		scripts: [{ attrs: {
			type: "module",
			async: !0,
			src: "/assets/index-HASH.js"
		} }]
	},
	"/": {
		filePath: "/ROOT/src/routes/index.tsx",
		children: void 0,
		css: ["/assets/accent-HASH.css"],
		preloads: [
			"/assets/routes-HASH.js",
			"/assets/Button-HASH.js",
			"/assets/Panel-HASH.js"
		]
	},
	"/about": {
		filePath: "/ROOT/src/routes/about.tsx",
		children: void 0,
		css: ["/assets/accent-HASH.css"],
		preloads: ["/assets/about-HASH.js", "/assets/Button-HASH.js"]
	},
	"/notes": {
		filePath: "/ROOT/src/routes/notes.tsx",
		children: void 0,
		css: ["/assets/accent-HASH.css"],
		preloads: ["/assets/notes-HASH.js", "/assets/Panel-HASH.js"]
	}
} });
export { tsrStartManifest };
