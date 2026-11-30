/* empty css                */
import { t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
// /node_modules/@stylexjs/stylex/lib/es/stylex.mjs
var styleq = {};
var hasRequiredStyleq;
function requireStyleq() {
	if (hasRequiredStyleq) return styleq;
	hasRequiredStyleq = 1;
	Object.defineProperty(styleq, "__esModule", { value: true });
	styleq.styleq = void 0;
	var cache = /* @__PURE__ */ new WeakMap();
	var compiledKey = "$$css";
	function createStyleq(options) {
		var disableCache;
		var disableMix;
		var transform;
		if (options != null) {
			disableCache = options.disableCache === true;
			disableMix = options.disableMix === true;
			transform = options.transform;
		}
		return function styleq() {
			var definedProperties = [];
			var className = "";
			var inlineStyle = null;
			var debugString = "";
			var nextCache = disableCache ? null : cache;
			var styles = new Array(arguments.length);
			for (var i = 0; i < arguments.length; i++) styles[i] = arguments[i];
			while (styles.length > 0) {
				var possibleStyle = styles.pop();
				if (possibleStyle == null || possibleStyle === false) continue;
				if (Array.isArray(possibleStyle)) {
					for (var _i = 0; _i < possibleStyle.length; _i++) styles.push(possibleStyle[_i]);
					continue;
				}
				var style = transform != null ? transform(possibleStyle) : possibleStyle;
				if (style.$$css != null) {
					var classNameChunk = "";
					if (nextCache != null && nextCache.has(style)) {
						var cacheEntry = nextCache.get(style);
						if (cacheEntry != null) {
							classNameChunk = cacheEntry[0];
							debugString = cacheEntry[2];
							definedProperties.push.apply(definedProperties, cacheEntry[1]);
							nextCache = cacheEntry[3];
						}
					} else {
						var definedPropertiesChunk = [];
						for (var prop in style) {
							var value = style[prop];
							if (prop === compiledKey) {
								var compiledKeyValue = style[prop];
								if (compiledKeyValue !== true) debugString = debugString ? compiledKeyValue + "; " + debugString : compiledKeyValue;
								continue;
							}
							if (typeof value === "string" || value === null) {
								if (!definedProperties.includes(prop)) {
									definedProperties.push(prop);
									if (nextCache != null) definedPropertiesChunk.push(prop);
									if (typeof value === "string") classNameChunk += classNameChunk ? " " + value : value;
								}
							} else console.error("styleq: ".concat(prop, " typeof ").concat(String(value), " is not \"string\" or \"null\"."));
						}
						if (nextCache != null) {
							var weakMap = /* @__PURE__ */ new WeakMap();
							nextCache.set(style, [
								classNameChunk,
								definedPropertiesChunk,
								debugString,
								weakMap
							]);
							nextCache = weakMap;
						}
					}
					if (classNameChunk) className = className ? classNameChunk + " " + className : classNameChunk;
				} else if (disableMix) {
					if (inlineStyle == null) inlineStyle = {};
					inlineStyle = Object.assign({}, style, inlineStyle);
				} else {
					var subStyle = null;
					for (var _prop in style) {
						var _value = style[_prop];
						if (_value !== void 0) {
							if (!definedProperties.includes(_prop)) {
								if (_value != null) {
									if (inlineStyle == null) inlineStyle = {};
									if (subStyle == null) subStyle = {};
									subStyle[_prop] = _value;
								}
								definedProperties.push(_prop);
								nextCache = null;
							}
						}
					}
					if (subStyle != null) inlineStyle = Object.assign(subStyle, inlineStyle);
				}
			}
			return [
				className,
				inlineStyle,
				debugString
			];
		};
	}
	var styleq$1 = styleq.styleq = createStyleq();
	styleq$1.factory = createStyleq;
	return styleq;
}
var styleqExports = /*@__PURE__*/ requireStyleq();
function props(...styles) {
	const [className, style, dataStyleSrc] = styleqExports.styleq(styles);
	const result = {};
	if (className != null && className !== "") result.className = className;
	if (style != null && Object.keys(style).length > 0) result.style = style;
	if (dataStyleSrc != null && dataStyleSrc !== "") result["data-style-src"] = dataStyleSrc;
	return result;
}
Object.freeze({});
// ui/Button.tsx
var import_jsx_runtime = require_jsx_runtime();
var styles = {
	base: {
		kysU6D: "uijyslct",
		ksu8eU: "uing3xce",
		kaIpWk: "ui1n08wk6",
		k8WAf4: "ui1vvogim",
		kg3NbH: "uiaope02 ui1tjwqsm",
		kGuDYH: "uiif65rj",
		k63SB2: "ui1s688f",
		kLWn49: "ui132q4wb",
		kkrTdU: "ui1ypdohk",
		kWkggS: "uij6r5nx ui1y1e0gm ui7c2oso",
		kMwMTN: "ui13looj7",
		k3XXqK: "ui1t137rt ui9v5kkp",
		kInvED: "ui1hl8ikr",
		k1ekBW: "uiuo13n2",
		kIyJzY: "uigdialr",
		$$css: true
	},
	quiet: {
		kWkggS: "uijbqb8w uiyxgjom",
		kMwMTN: "ui1qat6kx",
		$$css: true
	},
	block: {
		k1xSpc: "ui1lliihq",
		kzqmXN: "uih8yej3",
		$$css: true
	}
};
function Button({ children, quiet = false, block = false, style }) {
	return /* @__PURE__ */ (0, import_jsx_runtime.jsx)("button", {
		type: "button",
		...props(styles.base, quiet && styles.quiet, block && styles.block, style),
		children
	});
}
export { props as n, Button as t };

//# sourceMappingURL=Button-HASH.js.map