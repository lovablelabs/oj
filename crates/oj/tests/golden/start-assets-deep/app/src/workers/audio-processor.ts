// An AudioWorklet processor: a module with no imports, bundled as a worker
// for its URL alone.
declare class AudioWorkletProcessor {
  readonly port: MessagePort;
}
declare function registerProcessor(name: string, processor: unknown): void;

const GAIN = 0.5;

class GainProcessor extends AudioWorkletProcessor {
  process(inputs: Float32Array[][], outputs: Float32Array[][]): boolean {
    const input = inputs[0];
    const output = outputs[0];
    for (let channel = 0; channel < output.length; channel++) {
      const from = input[channel];
      const to = output[channel];
      for (let i = 0; i < to.length; i++) to[i] = (from?.[i] ?? 0) * GAIN;
    }
    return true;
  }
}

registerProcessor("gain-processor", GainProcessor);
