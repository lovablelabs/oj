// `experimental.renderBuiltUrl` in an SSR build: the function is told
// `ssr: true`, and a relative answer changes nothing (a server's URLs are
// never relative), the file under the base instead.
export default {
  base: "/app/",
  build: { ssr: "src/entry-server.js", assetsInlineLimit: 0 },
  experimental: {
    renderBuiltUrl(filename, { hostId, hostType, type, ssr }) {
      const host = `${hostType}:${hostId.replace(/-[^./]+(?=\.[a-z]+$)/, "")}`;
      if (type === "public") return `https://cdn.example.com/public/${filename}?host=${host}&ssr=${ssr}`;
      if (filename.endsWith(".txt")) return { relative: true };
      return `https://cdn.example.com/${filename}?host=${host}&ssr=${ssr}`;
    },
  },
};
