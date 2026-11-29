(function() {
	// src/lib/w.ts
	self.onmessage = (e) => {
		self.postMessage(e.data.reduce((a, b) => a + b, 0));
	};
})();
