// A percent-encoded base: Vite joins its decoded form (`decodedBase`) into
// every URL the build writes, while `import.meta.env.BASE_URL` keeps the
// encoded value.
export default { base: "/my%20app/", build: { assetsInlineLimit: 0 } };
