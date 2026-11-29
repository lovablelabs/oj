self.onmessage = (e: MessageEvent<string>) => {
  let h = 0;
  for (const ch of e.data) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
  self.postMessage(h.toString(16));
};
