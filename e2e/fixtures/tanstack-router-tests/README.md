# TanStack Router test fixtures

The test fixtures of `@tanstack/router-plugin` (its code splitter's inputs and
snapshots, `code-splitter/`, `add-hmr/` and `delete-nodes/`) and `@tanstack/router-generator`
(its generator's apps and snapshots, `generator/`), copied as they are from
the TanStack Router repository at tag `v1.168.43` (MIT, see LICENSE). oj's
route code splitter (`oj_compiler::route_split`) and route tree generator
(`oj_route_tree`) are checked against them statement by statement and byte by
byte: `crates/oj_compiler/src/route_split.rs` (`the_splitter_matches_tanstacks_fixtures`),
`crates/oj_compiler/src/route_split/ported_tests.rs` (the `delete-nodes` suite, and a
check that `VERSION` is the router-plugin version `../start-config-package` installs)
and `crates/oj_route_tree/tests/parity.rs` (`the_generator_matches_tanstacks_fixtures`).

To check against another version, point `OJ_TANSTACK_ROUTER_TESTS` at that
checkout's `packages/router-plugin/tests`; the tests read this copy otherwise.
Refresh this copy with the version bump that needs it:

    tag=v1.168.43
    curl -sL https://github.com/TanStack/router/archive/refs/tags/$tag.tar.gz | tar xz -C /tmp
    src=/tmp/router-${tag#v}/packages
    rm -rf router-plugin router-generator
    mkdir -p router-plugin/tests/{code-splitter,add-hmr,delete-nodes} router-generator/tests
    cp -r $src/router-plugin/tests/code-splitter/{test-files,snapshots} router-plugin/tests/code-splitter/
    cp -r $src/router-plugin/tests/add-hmr/{test-files,snapshots} router-plugin/tests/add-hmr/
    cp -r $src/router-plugin/tests/delete-nodes/{test-files,snapshots} router-plugin/tests/delete-nodes/
    cp -r $src/router-generator/tests/generator router-generator/tests/
    cp /tmp/router-${tag#v}/LICENSE .
