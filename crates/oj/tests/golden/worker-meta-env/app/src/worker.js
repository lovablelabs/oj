self.onmessage = () => {
  self.postMessage([import.meta.env.MODE, import.meta.env.DEV, import.meta.url, import.meta.env.BASE_URL]);
};
