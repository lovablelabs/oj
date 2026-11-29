// \0tanstack-start-manifest:v
var tsrStartManifest = () => ({ routes: {
	__root__: {
		filePath: "/ROOT/src/routes/__root.tsx",
		children: [
			"/",
			"/about",
			"/tracking"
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
		preloads: ["/assets/routes-HASH.js"]
	},
	"/about": {
		filePath: "/ROOT/src/routes/about.tsx",
		children: void 0,
		preloads: ["/assets/about-HASH.js"]
	},
	"/tracking": {
		filePath: "/ROOT/src/routes/tracking.tsx",
		children: void 0,
		preloads: ["/assets/x-HASH.js"]
	}
} });
export { tsrStartManifest };
