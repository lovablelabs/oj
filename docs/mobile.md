# oj inside an app

`crates/oj_mobile` builds the dev server as a static library with a C ABI
(`include/oj_mobile.h`), for an app that shows a project in a WebView and
serves it from inside the app over the loopback interface: the page loads
`http://127.0.0.1:<port>/`, the same `oj dev` serves on a laptop, HMR socket
included. The server is `oj dev`'s, on runtimes of its own, so the app's
threads never run it.

## The calls

| Call | What it does |
| --- | --- |
| `oj_mobile_unpack(archive, dest)` | Unpacks a tar (gzip or plain) under `dest`. An entry that would land outside it is left out. |
| `oj_mobile_start(root, port, options_json)` | Starts the server on `root`; returns the port. Blocks until it answers requests. |
| `oj_mobile_status()` | JSON: `state` (`stopped`, `starting`, `running`, `restarting`, `failed`), `port`, `root`, `generation`, `error`, `restartReason`. |
| `oj_mobile_files_changed(changes_json)` | `{"created":[],"modified":[],"removed":[]}`: files the app wrote itself. |
| `oj_mobile_stop()` | Stops the server and returns once it is gone. |
| `oj_mobile_last_error()`, `oj_mobile_free()` | The last error's text; frees a string the library returned. |

Every call survives a panic and reports it as an error.

## How an app uses it

1. Get the workspace onto the device: the project's files, its `node_modules`
   and, when there is one, its `.oj-cache`, as one archive. The app downloads
   it and hands it to `oj_mobile_unpack`. Nothing installs on the device;
   the dependencies come installed.
2. `oj_mobile_start(root, 0, NULL)` and point the WebView at the port it
   returns. The app's network policy has to allow plain HTTP to the loopback
   address (`NSAllowsLocalNetworking` on iOS, cleartext to `127.0.0.1` on
   Android).
3. When the app learns of an edit (on a phone that is a commit arriving over
   the network, not a keystroke), it writes the file and calls
   `oj_mobile_files_changed`. Each path goes down the watcher's own road: HMR
   for a module, a restart for a config file. The filesystem watcher runs
   too, so an edit it sees is handled once; telling the server is what makes
   the update immediate where the platform's watcher is slow or absent.
4. A restart the server asks for is a stop and a start in this process, on
   the same port: `oj dev` execs itself, which an app cannot. The status's
   `generation` counts starts, so a poll sees a restart that came and went.
5. `oj_mobile_stop()` when the project closes.

## What runs on the device

Everything `oj dev` does natively runs as is: the config read, the module
pipeline, the dependency pre-bundle, Sass and plain CSS, HMR. A project whose
config or stylesheets need the JavaScript engine (a plugin oj does not do
natively, a Tailwind compile the cache does not hold) needs V8 linked in:
`oj_mobile` links what `oj_server` links, V8 included. On iOS V8 runs without
its JIT (the platform allows none outside WebKit); rusty_v8 builds its device
target that way.

## Building

`tools/mobile/build-ios.sh` builds the device and simulator libraries and
assembles `dist/mobile/OjMobile.xcframework` with the header and module map.
It runs on a Mac with Xcode. Two things the script's comments spell out:
rusty_v8's prebuilt iOS libraries start at v152.0.0, so the V8 version oj
pins may need a source build or a `RUSTY_V8_ARCHIVE`; and rquickjs builds
its bindings with bindgen on these targets, which needs libclang (Xcode's).

On these targets blake3 uses its pure-Rust kernel (its NEON kernel is a C
file) and rquickjs its bindgen feature; both are target-specific
dependencies of `oj_mobile`, so nothing changes for the other targets.

Android is the same library as a `.so` per ABI under `jniLibs`; the script
for it does not exist yet.

## Children and threads

`oj dev` runs some work in children of its own binary (`engine-job`,
`start-script`, `typecheck-worker`) and execs itself to restart. The library
runs engine jobs in process (it never names a binary for them), restarts in
process, and never starts the type checker. A Vite config whose server
environment is runner-backed still pre-seeds its deps in a child, which an
app cannot spawn; that path fails over to the host's own optimizer, as it
does when the child fails.
