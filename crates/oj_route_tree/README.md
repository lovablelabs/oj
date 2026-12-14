# oj_route_tree

TanStack Router's file-based route tree generator (`@tanstack/router-generator`)
ported to Rust: the physical and virtual route crawls, the route file
transform, and the generated tree written the way the generator's Prettier
pass writes it, so a tree written by oj is byte for byte the tree the
framework's own plugin would write.

What the port does not cover comes back as `Error::Unsupported`, so a caller
can run the package instead: scaffolding of empty route files, generator
plugins and custom scaffolding templates, a virtual route module that is not
statically evaluable, a route file that parses as TypeScript but not under
the TSX grammar the package reads it with (Babel's parser takes a generic
arrow `<T>(x: T) => x` there, oxc's does not), a `routeFileIgnorePattern`
the regex crate cannot say the same way (a lookaround, a backreference, an
empty class), a header or footer entry the printer has no form for in a
style other than the default. The package's own generator fixtures drive
the parity test (the copy under `e2e/fixtures/tanstack-router-tests`, or a
checkout's `packages/router-plugin/tests` that `OJ_TANSTACK_ROUTER_TESTS`
names).
