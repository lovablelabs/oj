import { t as createServerRpc } from "./createServerRpc-HASH.js";
import { t as createServerFn } from "./createServerFn-HASH.js";
// src/lib/count.functions.ts?tss-serverfn-split
var countLetters_createServerFn_handler = createServerRpc({
	id: "c4322671fc26cea944d9f6e402ff8ad796cff93362f04b11ed9d87c91a9be300",
	name: "countLetters",
	filename: "src/lib/count.functions.ts"
}, (opts) => countLetters.__executeServer(opts));
var countLetters = createServerFn({ method: "GET" }).inputValidator((word) => word).handler(countLetters_createServerFn_handler, async ({ data }) => data.length);
var countVowels_createServerFn_handler = createServerRpc({
	id: "b8a963f6d40cd03af8c0f8270264d67aea5ec0f95358f2fe7a7363308d353a84",
	name: "countVowels",
	filename: "src/lib/count.functions.ts"
}, (opts) => countVowels.__executeServer(opts));
var countVowels = createServerFn({ method: "GET" }).inputValidator((word) => word).handler(countVowels_createServerFn_handler, async ({ data }) => (data.match(/[aeiou]/gi) ?? []).length);
export { countLetters_createServerFn_handler, countVowels_createServerFn_handler };

//# sourceMappingURL=count.functions-HASH.js.map