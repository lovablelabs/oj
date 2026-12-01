import { t as createServerRpc } from "./createServerRpc-HASH.js";
import { t as createServerFn } from "./createServerFn-HASH.js";
// src/lib/greet.functions.ts?tss-serverfn-split
var greet_createServerFn_handler = createServerRpc({
	id: "c0b910c79275d761463332a541504e097df280032f902fa149f52501a2649831",
	name: "greet",
	filename: "src/lib/greet.functions.ts"
}, (opts) => greet.__executeServer(opts));
var greet = createServerFn({ method: "GET" }).inputValidator((name) => name).handler(greet_createServerFn_handler, async ({ data }) => `hello ${data}`);
var shout_createServerFn_handler = createServerRpc({
	id: "83f4cd857df7841e482897ae283ffc057b429ff3189426cb21c50fb03150f98f",
	name: "shout",
	filename: "src/lib/greet.functions.ts"
}, (opts) => shout.__executeServer(opts));
var shout = createServerFn({ method: "GET" }).inputValidator((name) => name).handler(shout_createServerFn_handler, async ({ data }) => `${data.toUpperCase()}!`);
var whisper_createServerFn_handler = createServerRpc({
	id: "a85a13453996dec086ed51e25d2ec14b49478fa0b689e1ffa08966c3d5c116ba",
	name: "whisper",
	filename: "src/lib/greet.functions.ts"
}, (opts) => whisper.__executeServer(opts));
var whisper = createServerFn({ method: "GET" }).inputValidator((name) => name).handler(whisper_createServerFn_handler, async ({ data }) => `(${data.toLowerCase()})`);
export { greet_createServerFn_handler, shout_createServerFn_handler, whisper_createServerFn_handler };

//# sourceMappingURL=greet.functions-HASH.js.map