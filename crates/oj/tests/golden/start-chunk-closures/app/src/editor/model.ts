import { parse, type Token } from "@app/vendor/parsing";

export interface EditorPlugin {
  name: string;
  run(tokens: Token[]): Token[];
}

export interface Model {
  tokens: Token[];
  plugins: EditorPlugin[];
  apply(name: string): Token[];
}

export function createModel(source: string, plugins: EditorPlugin[]): Model {
  const model: Model = {
    tokens: parse(source),
    plugins,
    apply(name) {
      const plugin = plugins.find((p) => p.name === name);
      if (plugin) model.tokens = plugin.run(model.tokens);
      return model.tokens;
    },
  };
  return model;
}
