(function() {
	// src/workers/sum.ts
	self.onmessage = (e) => {
		self.postMessage(e.data.reduce((a, b) => a + b, 0));
	};
})();
