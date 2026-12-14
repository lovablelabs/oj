# Route files for the installed splitter parity test

Route files in the shapes an app may write and the plugin's own fixtures
(`e2e/fixtures/tanstack-router-tests`) do not: option values under `as`,
methods and accessors as options, options via a variable, shared classes,
enums and types, `export default` routes, re-exports, `import.meta.env`,
top-level await, decorators, a hashbang, directives, a byte order mark, CRLF
line endings, a route group's `codeSplitGroupings`, user bindings named like
the splitter's, a file that does not parse. `route_split`'s
`the_splitter_matches_the_installed_package` compiles each one for the
client and the server, in a dev server and in a build, under three
groupings, with oj's splitter and with the installed `@tanstack/router-plugin`
(`../compile.mjs`), and compares statement by statement.

A name holding `.throws.` marks a route file the installed package throws on
under at least one configuration (a class as the component, a member
expression, `satisfies`, a `!`, a call holding JSX, a destructured parameter
with a default, a module that does not parse, a top-level `hot` in a dev
client); there the test checks that oj's modules parse and keep the route
file's exports instead of comparing. The outputs oj differs from the package
on by design are listed in the test (`corpus_divergence`), each accepted for
the difference it is. Keep a file small and about one shape; the package
computes the expected outputs at test time, nothing generated is committed.
