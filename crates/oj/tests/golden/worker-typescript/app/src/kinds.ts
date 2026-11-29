export enum Kind {
  A = 1,
  B = 2,
}

const picked: Kind = Kind.B;
self.onmessage = (e: MessageEvent<number>) => {
  self.postMessage(picked + Kind.A + e.data);
};
