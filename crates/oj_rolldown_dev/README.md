# oj_rolldown_dev

Fork of [rolldown_dev](https://crates.io/crates/rolldown_dev) **1.5.0**
(source: [rolldown/rolldown](https://github.com/rolldown/rolldown)
`8f03933d`, `crates/rolldown_dev`), maintained for
[oj](https://github.com/lovablelabs/oj). Its sources under `src/` are
verbatim upstream; the one change is in `Cargo.toml`: the file watcher is
[`oj_rolldown_fs_watcher`](../oj_rolldown_fs_watcher), oj's fork of
`rolldown_fs_watcher`, in place of that crate. The fork's library keeps
upstream's name (`rolldown_fs_watcher`), so the `use` paths are unchanged.

Why: rolldown's watcher runs on an event debouncer whose thread woke once a
tick whether or not an event was queued, the whole of a dev server's idle
CPU (see [`oj_notify_debouncer_full`](../oj_notify_debouncer_full)). Cargo
cannot swap a dependency of a dependency, so the engine is forked to depend
on the forked watcher.

Until 1.5.0 this fork also carried changes of its own in `src/dev_engine.rs`:
a lazy compile queued no rebuild, and a client could be registered as
holding none of the engine's output. rolldown 1.5.0 renders a page's code
on its pull (`DevEngine::render_patch`), from what the page says it holds,
queues no build for a lazy route, and keeps no record of any client, which
is what those changes were for.

oj depends on this crate wherever upstream code names `rolldown_dev`,
renamed back through the dependency key:

```toml
rolldown_dev = { package = "oj_rolldown_dev", version = "0.5" }
```

- On a rolldown bump: replace `src/` with the new release's and update the
  `=1.x.y` versions and the dependencies in `Cargo.toml` (upstream's
  `Cargo.toml` says which moved); nothing else to carry.
- Drop the fork with `oj_rolldown_fs_watcher`, once rolldown's debouncer
  sleeps while idle.
- Not carried over from the published crate: its README (the rolldown
  repository's), `examples/` and the dev-dependencies only they used.
  `rustfmt.toml` and `LICENSE` are the upstream repository's (MIT).
