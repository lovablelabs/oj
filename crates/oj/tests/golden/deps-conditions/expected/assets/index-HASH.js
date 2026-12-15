// \0rolldown/runtime.js
var __create = Object.create;
var __defProp = Object.defineProperty;
var __getOwnPropDesc = Object.getOwnPropertyDescriptor;
var __getOwnPropNames = Object.getOwnPropertyNames;
var __getProtoOf = Object.getPrototypeOf;
var __hasOwnProp = Object.prototype.hasOwnProperty;
var __esmMin = (fn, res, err) => () => {
	if (err) throw err[0];
	try {
		return fn && (res = fn(fn = 0)), res;
	} catch (e) {
		throw err = [e], e;
	}
};
var __commonJSMin = (cb, mod) => () => (mod || (cb((mod = { exports: {} }).exports, mod, mod.exports), cb = null), mod.exports);
var __exportAll = (all, flags) => {
	let target = Object.setPrototypeOf({}, null);
	for (var name in all) __defProp(target, name, {
		get: all[name],
		enumerable: true
	});
	if (!(flags & 1)) __defProp(target, Symbol.toStringTag, { value: "Module" });
	return flags & 2 ? target : Object.preventExtensions(target);
};
var __copyProps = (to, from, except, desc) => {
	if (from && typeof from === "object" || typeof from === "function") {
		for (let key of __getOwnPropNames(from)) if (!__hasOwnProp.call(to, key) && key !== except) {
			desc = __getOwnPropDesc(from, key);
			__defProp(to, key, {
				get: desc && desc.get && !desc.configurable ? desc.get : () => from[key],
				enumerable: !desc || desc.enumerable
			});
		}
	}
	return to;
};
var __toESM = (mod, isNodeMode, target) => (target = mod != null ? __create(__getProtoOf(mod)) : {}, __copyProps(isNodeMode || !mod || !mod.__esModule || !__hasOwnProp.call(mod, "default") ? __defProp(target, "default", {
	value: mod,
	enumerable: true
}) : target, mod));
var __toCommonJS = (mod) => __hasOwnProp.call(mod, "module.exports") ? mod["module.exports"] : __copyProps(__defProp({}, "__esModule", { value: true }), mod);
var __requireESM = /* @__PURE__ */ (() => {
	var cache = /* @__PURE__ */ new WeakMap();
	return (mod) => {
		var value = cache.get(mod);
		if (value) return value;
		value = __toCommonJS(mod);
		cache.set(mod, value);
		return value;
	};
})();
// \0vite/modulepreload-HASH.js
(function polyfill() {
	const relList = document.createElement("link").relList;
	if (relList && relList.supports && relList.supports("modulepreload")) return;
	for (const link of document.querySelectorAll("link[rel=\"modulepreload\"]")) processPreload(link);
	new MutationObserver((mutations) => {
		for (const mutation of mutations) {
			if (mutation.type !== "childList") continue;
			for (const node of mutation.addedNodes) if (node.tagName === "LINK" && node.rel === "modulepreload") processPreload(node);
		}
	}).observe(document, {
		childList: true,
		subtree: true
	});
	function getFetchOpts(link) {
		const fetchOpts = {};
		if (link.integrity) fetchOpts.integrity = link.integrity;
		if (link.referrerPolicy) fetchOpts.referrerPolicy = link.referrerPolicy;
		if (link.crossOrigin === "use-credentials") fetchOpts.credentials = "include";
		else if (link.crossOrigin === "anonymous") fetchOpts.credentials = "omit";
		else fetchOpts.credentials = "same-origin";
		return fetchOpts;
	}
	function processPreload(link) {
		if (link.ep) return;
		link.ep = true;
		const fetchOpts = getFetchOpts(link);
		fetch(link.href, fetchOpts);
	}
})();
// vendor/consumer/node_modules/cond-pkg/browser.js
var target = "cond-pkg:browser";
var flavor = "browser";
// vendor/consumer/node_modules/cond-pkg/env/production.js
var env = "cond-pkg/env:production";
// vendor/consumer/node_modules/dual-format/shared.js
var require_shared = /* @__PURE__ */ __commonJSMin(((exports, module) => {
	module.exports = { wrap(s, kind) {
		return "[" + kind + ":" + s + "]";
	} };
}));
// vendor/consumer/node_modules/dual-format/index.mjs
var import_shared = /* @__PURE__ */ __toESM(require_shared(), 1);
var kind = "dual-format:import";
function format(s) {
	return import_shared.default.wrap(s, kind);
}
// __vite-optional-peer-dep:missing-peer:motion-like
var __vite_optional_peer_dep_missing_peer_motion_like_exports = /* @__PURE__ */ __exportAll({ default: () => __vite_optional_peer_dep_missing_peer_motion_like_default });
var __vite_optional_peer_dep_missing_peer_motion_like_default;
var init___vite_optional_peer_dep_missing_peer_motion_like = __esmMin((() => {
	__vite_optional_peer_dep_missing_peer_motion_like_default = {};
	throw new Error(`Could not resolve "missing-peer" imported by "motion-like". Is it installed?`);
}));
// vendor/consumer/node_modules/motion-like/dist/index.mjs
var isValidProp = () => true;
try {
	isValidProp = (init___vite_optional_peer_dep_missing_peer_motion_like(), __requireESM(__vite_optional_peer_dep_missing_peer_motion_like_exports)).default;
} catch {}
function animate(name) {
	return `motion-like:import ${name} valid=${isValidProp(name)}`;
}
// __vite-browser-external
var require___vite_browser_external = /* @__PURE__ */ __commonJSMin(((exports, module) => {
	module.exports = {};
}));
// vendor/consumer/node_modules/cjs-browser-field/lib/transport-browser.js
var require_transport_browser = /* @__PURE__ */ __commonJSMin(((exports) => {
	exports.name = "transport:browser";
}));
// vendor/consumer/node_modules/env-reader/index.js
var import_cjs_browser_field = /* @__PURE__ */ __toESM((/* @__PURE__ */ __commonJSMin(((exports, module) => {
	var io = require___vite_browser_external();
	var transport = require_transport_browser();
	module.exports = { describe() {
		const ioName = io && typeof io.read === "function" ? io.read() : "io:empty";
		return "cjs-browser-field " + transport.name + " " + ioName;
	} };
})))(), 1);
var hasProcess = typeof process !== "undefined" && true;
function flags() {
	return {
		nodeEnv: hasProcess ? "production" : "no-process",
		publicX: hasProcess ? "public-x" : "no-process",
		unset: hasProcess ? {}.NEXT_PUBLIC_UNSET : "no-process",
		optimized: true
	};
}
// vendor/consumer/node_modules/deep-host/node_modules/deep-leaf/index.js
function leaf() {
	return "deep-leaf";
}
// vendor/consumer/node_modules/deep-host/index.js
function host() {
	return "deep-host(" + leaf() + ")";
}
// \0vite/preload-helper.js
var scriptRel = "modulepreload";
var assetsURL = function(dep) {
	return "/" + dep;
};
var seen = {};
var failedCssLinks = {};
var isCssPreloadUrl = function isCssPreloadUrl(url) {
	return url.pathname.endsWith(".css");
};
var preloadOnce = function preloadOnce(seen, href, preload) {
	if (href in seen) return seen[href];
	const promise = preload();
	if (!promise) {
		seen[href] = void 0;
		return;
	}
	const preloadPromise = promise.then(() => {
		seen[href] = void 0;
	}, (err) => {
		delete seen[href];
		throw err;
	});
	seen[href] = preloadPromise;
	return preloadPromise;
};
var __vitePreload = function preload(baseModule, deps, importerUrl) {
	let promise = Promise.resolve();
	if (deps && deps.length > 0) {
		let preloadedHrefs;
		const cspNonceMeta = document.querySelector("meta[property=csp-nonce]");
		const cspNonce = cspNonceMeta?.nonce || cspNonceMeta?.getAttribute("nonce");
		function allSettled(promises) {
			return Promise.all(promises.map((p) => Promise.resolve(p).then((value) => ({
				status: "fulfilled",
				value
			}), (reason) => ({
				status: "rejected",
				reason
			}))));
		}
		function importMetaResolve(specifier) {
			if (import.meta.resolve) return new URL(import.meta.resolve(specifier));
			return new URL(
				specifier,
				/** #__KEEP__ */
				import.meta.url
			);
		}
		promise = allSettled(deps.map((depString) => {
			depString = assetsURL(depString, importerUrl);
			const dep = importMetaResolve(depString);
			const isCss = isCssPreloadUrl(dep);
			return preloadOnce(seen, dep.href, () => {
				if (preloadedHrefs === void 0) {
					preloadedHrefs = {
						all: /* @__PURE__ */ new Set(),
						styles: /* @__PURE__ */ new Set()
					};
					const links = document.getElementsByTagName("link");
					for (let i = links.length - 1; i >= 0; i--) {
						const link = links[i];
						preloadedHrefs.all.add(link.href);
						if (link.rel === "stylesheet") preloadedHrefs.styles.add(link.href);
					}
				}
				const preloadedHrefSet = isCss ? preloadedHrefs.styles : preloadedHrefs.all;
				const failedCssLink = isCss ? failedCssLinks[dep.href] : void 0;
				if (!failedCssLink && preloadedHrefSet.has(dep.href)) return;
				const link = document.createElement("link");
				link.rel = isCss ? "stylesheet" : scriptRel;
				if (!isCss) link.as = "script";
				link.crossOrigin = "";
				link.href = dep.href;
				if (cspNonce) link.setAttribute("nonce", cspNonce);
				if (failedCssLink) delete failedCssLinks[dep.href];
				if (failedCssLink?.isConnected) failedCssLink.replaceWith(link);
				else document.head.appendChild(link);
				if (isCss) return new Promise((res, rej) => {
					const handleSettle = (e) => {
						link.removeEventListener("load", handleSettle);
						link.removeEventListener("error", handleSettle);
						if (e.type === "error") {
							failedCssLinks[dep.href] = link;
							rej(/* @__PURE__ */ new Error(`Unable to preload CSS for ${dep}`));
						} else res(e);
					};
					link.addEventListener("load", handleSettle);
					link.addEventListener("error", handleSettle);
				});
			});
		}).filter((p) => p !== void 0));
	}
	function handlePreloadError(err) {
		const e = new Event("vite:preloadError", { cancelable: true });
		e.payload = err;
		window.dispatchEvent(e);
		if (!e.defaultPrevented) throw err;
	}
	return promise.then((res) => {
		for (const item of res || []) {
			if (item.status !== "rejected") continue;
			handlePreloadError(item.reason);
		}
		return baseModule().catch(handlePreloadError);
	});
};
// vendor/consumer/index.js
function report() {
	return {
		condition: target,
		flavor,
		env,
		dual: {
			kind,
			formatted: format("x")
		},
		motion: animate("fade"),
		browserField: import_cjs_browser_field.default.describe(),
		flags: flags(),
		nested: host()
	};
}
async function loadPlugin() {
	return (await __vitePreload(() => import("./markdown-HASH.js"), [])).default;
}
// src/worker.ts?worker
function WorkerWrapper(options) {
	return new Worker("/assets/worker-HASH.js", { name: options?.name });
}
// src/main.ts
var out = document.createElement("pre");
out.textContent = JSON.stringify(report(), null, 2);
document.body.appendChild(out);
loadPlugin().then((plugin) => {
	out.textContent += `\n${plugin.name}: ${plugin.render("lazy")}`;
});
var worker = new WorkerWrapper();
worker.onmessage = (event) => {
	out.textContent += `\nworker: ${event.data}`;
};
worker.postMessage("go");
export { __toESM as n, require_shared as t };
