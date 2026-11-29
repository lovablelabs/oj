import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import { installProcessor, mediaUrls, startDecoder } from "@app/assets/media-urls";
import { loadWidget } from "@app/lib/flag-gated";
import { loadLocale } from "@app/lib/vite-ignore";

export const Route = createFileRoute("/media")({
  component: Media,
});

function Media() {
  const [size, setSize] = useState(0);
  const [widget, setWidget] = useState("");
  useEffect(() => {
    loadWidget().then(setWidget);
    return startDecoder(setSize);
  }, []);
  const onPlay = async () => {
    const info = await installProcessor(new AudioContext());
    const locale = await loadLocale(navigator.language);
    setWidget(`${info} ${Object.keys(locale.default).length}`);
  };
  return (
    <section>
      <p>
        wasm at {mediaUrls.blobUrl}: {size} bytes
      </p>
      <p>{widget}</p>
      <button onClick={onPlay}>play</button>
    </section>
  );
}
