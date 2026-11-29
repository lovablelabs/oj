import { d as TSS_SERVER_FUNCTION, t as createServerFn } from "./createServerFn-HASH.js";
import { n as variant, t as add } from "./consumer-HASH.js";
// /node_modules/@tanstack/start-server-core/dist/esm/createServerRpc.js
var createServerRpc = (serverFnMeta, splitImportFn) => {
	const url = "/_serverFn/" + serverFnMeta.id;
	return Object.assign(splitImportFn, {
		url,
		serverFnMeta,
		[TSS_SERVER_FUNCTION]: true
	});
};
// src/routes/index.tsx?tss-serverfn-split
var getSum_createServerFn_handler = createServerRpc({
	id: "be2f3ac474119dfb9b8c8cf16c9066c4ff24e60bad275a0a71fed82c245af4d5",
	name: "getSum",
	filename: "src/routes/index.tsx"
}, (opts) => getSum.__executeServer(opts));
var getSum = createServerFn({ method: "GET" }).handler(getSum_createServerFn_handler, async () => ({
	sum: add(2, 3),
	variant
}));
export { getSum_createServerFn_handler };

//# sourceMappingURL=routes-HASH1.js.map