import { lazy, Suspense, useMemo, useState } from "react";

import { parse } from "@app/vendor/parsing";
import { bounds } from "@app/vendor/shapes";
import { History } from "./history";
import { bindKeys } from "./keymap";
import { createModel } from "./model";
import { bold } from "./plugins/bold";
import { link } from "./plugins/link";
import { Toolbar } from "./toolbar";
import "./editor.css";

const Preview = lazy(() => import("./preview"));

export default function EditorBody({ initial }: { initial: string }) {
  const model = useMemo(() => createModel(initial, [bold, link]), [initial]);
  const [history] = useState(() => new History<string>());
  const [text, setText] = useState(initial);
  const box = bounds([
    { kind: "rect", x: 0, y: 0, w: 320, h: 200 },
    { kind: "circle", x: 160, y: 100, r: 40 },
  ]);
  return (
    <div className="editor" style={{ minHeight: box.h }} onKeyDown={bindKeys(model)}>
      <Toolbar model={model} />
      <textarea
        value={text}
        onChange={(e) => {
          history.push(text);
          setText(e.target.value);
        }}
      />
      <Suspense fallback={null}>
        <Preview tokens={parse(text)} />
      </Suspense>
    </div>
  );
}
