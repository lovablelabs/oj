// `experimental.renderBuiltUrl`: every output URL is asked of the config's
// function, per file and host. Assets go to a CDN with the host echoed (its
// kind and its id, a chunk's hash dropped), so the answer pins what Vite
// hands the function from a chunk, a sheet (its `cssAssetName`) and a page;
// public files take a prefix of their own; an svg's URL is a runtime
// expression (chunks only); a text file and the page's icon are written
// relative to their host, a font under the base, whatever the base says.
export default {
  base: "/app/",
  build: { assetsInlineLimit: 0 },
  experimental: {
    renderBuiltUrl(filename, { hostId, hostType, type, ssr }) {
      const host = `${hostType}:${hostId.replace(/-[^./]+(?=\.[a-z]+$)/, "")}`;
      if (type === "public") return `https://cdn.example.com/public/${filename}?host=${host}`;
      if (filename.endsWith(".svg")) return { runtime: `window.__assetBase(${JSON.stringify(filename)})` };
      if (filename.endsWith(".txt") || (hostType === "html" && filename.endsWith(".ico"))) return { relative: true };
      if (filename.endsWith(".woff2")) return { relative: false };
      return `https://cdn.example.com/${filename}?host=${host}&ssr=${ssr}`;
    },
  },
};
