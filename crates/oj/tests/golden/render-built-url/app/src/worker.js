self.onmessage = (e) => {
  self.postMessage(`worker got ${e.data}`);
};
