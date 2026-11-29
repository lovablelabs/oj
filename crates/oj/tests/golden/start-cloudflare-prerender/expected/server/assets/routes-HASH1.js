import { d as TSS_SERVER_FUNCTION, t as createServerFn } from "./createServerFn-HASH.js";
import { t as shout } from "./format-HASH.js";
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
var getGreeting_createServerFn_handler = createServerRpc({
	id: "722a7b2a18224883862da36d612074636cfea4b54d397bb913968823fc5e779d",
	name: "getGreeting",
	filename: "src/routes/index.tsx"
}, (opts) => getGreeting.__executeServer(opts));
var getGreeting = createServerFn({ method: "GET" }).handler(getGreeting_createServerFn_handler, async () => ({ text: shout(`hello from server`) }));
export { getGreeting_createServerFn_handler };

//# sourceMappingURL=routes-HASH1.js.map