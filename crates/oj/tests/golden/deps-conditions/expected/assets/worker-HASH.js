(function() {
	// vendor/consumer/node_modules/cond-pkg/browser.js
	const target = "cond-pkg:browser";
	const flavor = "browser";
	// vendor/consumer/node_modules/cond-pkg/env/production.js
	const env = "cond-pkg/env:production";
	// vendor/consumer/node_modules/env-reader/index.js
	const hasProcess = typeof process !== "undefined" && true;
	function flags() {
		return {
			nodeEnv: hasProcess ? "production" : "no-process",
			publicX: hasProcess ? "public-x" : "no-process",
			unset: hasProcess ? {}.NEXT_PUBLIC_UNSET : "no-process",
			optimized: true
		};
	}
	// vendor/consumer/worker.js
	function workerReport() {
		return {
			condition: target,
			flavor,
			env,
			nodeEnv: flags().nodeEnv
		};
	}
	// src/worker.ts
	self.onmessage = () => {
		self.postMessage(JSON.stringify(workerReport()));
	};
})();
