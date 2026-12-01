// \0tanstack-start-manifest:v
var tsrStartManifest = () => ({ routes: {
	__root__: {
		filePath: "/ROOT/src/routes/__root.tsx",
		children: [
			"/",
			"/about",
			"/docs",
			"/notes",
			"/widget"
		],
		css: ["/assets/vendor-HASH.css", "/assets/index-HASH.css"],
		preloads: [
			"/assets/index-HASH.js",
			"/assets/rolldown-runtime-HASH.js",
			"/assets/app-shared-HASH.js",
			"/assets/vendor-HASH.js",
			"/assets/vendor-ui-eager-HASH.js"
		],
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
	"/docs": {
		filePath: "/ROOT/src/routes/docs.tsx",
		children: void 0,
		preloads: ["/assets/docs-HASH.js"]
	},
	"/notes": {
		filePath: "/ROOT/src/routes/notes.tsx",
		children: void 0,
		css: ["/assets/accent-HASH.css"],
		preloads: [
			"/assets/notes-HASH.js",
			"/assets/Panel-HASH.js",
			"/assets/data-fn/strings-HASH.js"
		]
	},
	"/widget": {
		filePath: "/ROOT/src/routes/widget.tsx",
		children: void 0,
		preloads: ["/assets/widget-HASH.js", "/assets/data-fn/dates-HASH.js"]
	}
} });
export { tsrStartManifest };
