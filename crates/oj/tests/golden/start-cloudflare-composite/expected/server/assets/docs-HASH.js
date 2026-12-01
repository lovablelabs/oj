import { n as require_react, t as require_jsx_runtime } from "./jsx-runtime-HASH.js";
// src/content/intro.mdx
var import_jsx_runtime = require_jsx_runtime();
var frontmatter = {
	"side": "server",
	"words": 27
};
function _createMdxContent(props) {
	const _components = {
		h1: "h1",
		li: "li",
		p: "p",
		strong: "strong",
		ul: "ul",
		...props.components
	};
	return (0, import_jsx_runtime.jsxs)(import_jsx_runtime.Fragment, { children: [
		(0, import_jsx_runtime.jsx)(_components.h1, { children: "Intro" }),
		"\n",
		(0, import_jsx_runtime.jsxs)(_components.p, { children: [
			"A paragraph of ",
			(0, import_jsx_runtime.jsx)(_components.strong, { children: "content" }),
			", compiled by the MDX plugin after a transform of\nthe config's own appended what each environment needs."
		] }),
		"\n",
		(0, import_jsx_runtime.jsxs)(_components.ul, { children: [
			"\n",
			(0, import_jsx_runtime.jsx)(_components.li, { children: "one" }),
			"\n",
			(0, import_jsx_runtime.jsx)(_components.li, { children: "two" }),
			"\n"
		] })
	] });
}
function MDXContent(props = {}) {
	const { wrapper: MDXLayout } = props.components || {};
	return MDXLayout ? (0, import_jsx_runtime.jsx)(MDXLayout, {
		...props,
		children: (0, import_jsx_runtime.jsx)(_createMdxContent, { ...props })
	}) : _createMdxContent(props);
}
require_react();
var SvgSpark = (props) => /* @__PURE__ */ (0, import_jsx_runtime.jsx)("svg", {
	xmlns: "http://www.w3.org/2000/svg",
	viewBox: "0 0 24 24",
	width: 24,
	height: 24,
	...props,
	children: /* @__PURE__ */ (0, import_jsx_runtime.jsx)("path", {
		d: "M12 2l2.4 7.6L22 12l-7.6 2.4L12 22l-2.4-7.6L2 12l7.6-2.4z",
		fill: "currentColor"
	})
});
// src/icons/spark.svg?raw
var spark_default$1 = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\" width=\"24\" height=\"24\"><path d=\"M12 2l2.4 7.6L22 12l-7.6 2.4L12 22l-2.4-7.6L2 12l7.6-2.4z\" fill=\"currentColor\"/></svg>\n";
// src/icons/spark.svg?url
var spark_default = "/assets/spark-HASH.svg";
// src/prose-inline.css?inline
var prose_inline_default = ".prose :where(strong),.prose :where(em){font-weight:600}.prose-inline :where(small),.prose-inline :where(sub){font-size:.8em}";
// src/routes/docs.tsx?tsr-split=component
function Docs() {
	return /* @__PURE__ */ (0, import_jsx_runtime.jsxs)("section", {
		className: "prose",
		children: [
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)("style", { dangerouslySetInnerHTML: { __html: prose_inline_default } }),
			/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("h2", { children: [/* @__PURE__ */ (0, import_jsx_runtime.jsx)(SvgSpark, {}), " docs"] }),
			/* @__PURE__ */ (0, import_jsx_runtime.jsx)(MDXContent, {}),
			/* @__PURE__ */ (0, import_jsx_runtime.jsxs)("p", {
				className: "prose-inline",
				children: [
					/* @__PURE__ */ (0, import_jsx_runtime.jsx)("small", { children: frontmatter.side }),
					" ",
					/* @__PURE__ */ (0, import_jsx_runtime.jsx)("img", {
						src: spark_default,
						alt: "",
						width: 16,
						height: 16
					}),
					" ",
					spark_default$1.length,
					" bytes"
				]
			})
		]
	});
}
export { Docs as component };

//# sourceMappingURL=docs-HASH.js.map