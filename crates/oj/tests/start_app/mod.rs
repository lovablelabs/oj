// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The Start fixture app and its servers, shared by the Start test files:
//! each test runs a private copy of e2e/fixtures/start-app, which shares the
//! fixture's installed `node_modules`. The fixture is installed by
//! `npm ci --prefix e2e/fixtures/start-app`; without it the tests skip, unless
//! `OJ_REQUIRE_FIXTURES` is set.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const WAIT: Duration = Duration::from_secs(120);

/// A private copy of the fixture's sources, removed on drop (a failing
/// assert included).
pub struct App(pub PathBuf);

impl Drop for App {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The installed fixture, or None (after saying why) when it is not.
fn installed_fixture() -> Option<PathBuf> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-app")
        .canonicalize()
        .unwrap();
    if !fixture.join("node_modules/@tanstack/react-start").is_dir() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the start-app fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-app");
        return None;
    }
    Some(fixture)
}

/// An empty root for one test's app under the temp dir, a stale one from an
/// earlier run removed.
fn fresh_root(prefix: &str, name: &str) -> PathBuf {
    let root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("{prefix}-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

/// The app, or None (after saying why) when the fixture is not installed.
pub fn app(name: &str) -> Option<App> {
    let fixture = installed_fixture()?;
    let root = fresh_root("oj-start-app", name);
    copy_sources(&fixture, &root);
    std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules")).unwrap();
    Some(App(root))
}

/// An app of `files` alone (none of the fixture's sources), sharing the
/// fixture's installed `node_modules`: a layout the fixture does not have, a
/// file-routed app, say. None (after saying why) when the fixture is not
/// installed.
pub fn app_from(name: &str, files: &[(&str, String)]) -> Option<App> {
    let fixture = installed_fixture()?;
    let root = fresh_root("oj-start-from", name);
    for (rel, body) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules")).unwrap();
    Some(App(root))
}

/// The app inside a directory whose node_modules holds the Cloudflare plugin
/// (e2e/fixtures/cloudflare-deps), as a workspace install puts it beside the
/// app's own: or None (after saying why) when either fixture is missing.
/// Both are removed on drop.
pub struct CloudflareApp {
    pub app: App,
    parent: PathBuf,
}

impl Drop for CloudflareApp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.parent);
    }
}

pub fn cloudflare_app(name: &str) -> Option<CloudflareApp> {
    let deps = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/cloudflare-deps")
        .canonicalize()
        .unwrap();
    if !deps.join("node_modules/@cloudflare/vite-plugin").is_dir() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the cloudflare-deps fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/cloudflare-deps");
        return None;
    }
    let source = app(name)?;
    let parent = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("oj-start-cf-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&parent);
    std::fs::create_dir_all(&parent).unwrap();
    std::os::unix::fs::symlink(deps.join("node_modules"), parent.join("node_modules")).unwrap();
    let root = parent.join("app");
    std::fs::rename(&source.0, &root).unwrap();
    Some(CloudflareApp {
        app: App(root),
        parent,
    })
}

/// Everything but installs and outputs: no node_modules, dist, caches, or a
/// route tree an earlier run generated.
fn copy_sources(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some("node_modules" | "dist" | ".oj-cache" | ".tanstack" | "routeTree.gen.ts")
        ) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            copy_sources(&path, &to.join(&name));
        } else {
            std::fs::copy(&path, to.join(&name)).unwrap();
        }
    }
}

/// A private copy of the config package fixture's sources
/// (e2e/fixtures/start-config-package: the `defineConfig()` of
/// `@lovable.dev/vite-tanstack-config`) sharing its installed
/// `node_modules`; None (after saying why) when it is not installed
/// (`npm ci --prefix e2e/fixtures/start-config-package`), unless
/// `OJ_REQUIRE_FIXTURES` is set.
pub fn config_package_app(name: &str) -> Option<PathBuf> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/fixtures/start-config-package")
        .canonicalize()
        .unwrap();
    if !fixture.join("node_modules/vite").is_dir() {
        assert!(
            std::env::var_os("OJ_REQUIRE_FIXTURES").is_none(),
            "OJ_REQUIRE_FIXTURES is set but the start-config-package fixture is not installed"
        );
        eprintln!("skipping: npm ci --prefix e2e/fixtures/start-config-package");
        return None;
    }
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "oj-start-config-package-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap().flatten() {
            if matches!(
                entry.file_name().to_str(),
                Some("node_modules" | "dist" | ".oj-cache" | ".tanstack")
            ) {
                continue;
            }
            let path = entry.path();
            let target = to.join(entry.file_name());
            if path.is_dir() {
                copy(&path, &target);
            } else {
                std::fs::copy(&path, &target).unwrap();
            }
        }
    }
    copy(&fixture, &root);
    std::os::unix::fs::symlink(fixture.join("node_modules"), root.join("node_modules")).unwrap();
    Some(root)
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A server process, stopped on drop, whose stdout and stderr are kept
/// together: either may carry an SSR error.
pub struct Server {
    child: Child,
    pub port: u16,
    output: Arc<Mutex<String>>,
}

impl Server {
    /// `oj dev <root>`, on the port it reports: oj moves to the next port
    /// when the one asked for was taken in the meantime.
    pub fn oj_dev(root: &Path) -> Server {
        Server::oj_dev_with(root, &[])
    }

    /// `oj dev <root>` with extra environment variables.
    pub fn oj_dev_with(root: &Path, env: &[(&str, &str)]) -> Server {
        Server::oj_dev_with_args(root, &[], env)
    }

    /// `oj dev <root> [args]` with extra environment variables.
    pub fn oj_dev_with_args(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Server {
        Server::oj_dev_port(root, free_port(), args, env)
    }

    /// [`Server::oj_dev_with_args`] with `removed` taken out of the child's
    /// environment: what a test must not inherit from the one running it.
    pub fn oj_dev_without(
        root: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        removed: &[&str],
    ) -> Server {
        let port = free_port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_oj"));
        command
            .arg("dev")
            .arg(root)
            .args(["--port", &port.to_string()])
            .args(args)
            .envs(env.iter().copied())
            .current_dir(root);
        for name in removed {
            command.env_remove(name);
        }
        let mut server = Server::spawn(&mut command);
        server.wait_listening(Instant::now() + WAIT);
        server
    }

    /// `oj dev <root> --port <port>`: a restart on the same port, which the
    /// cached config extraction is keyed by.
    pub fn oj_dev_on(root: &Path, port: u16) -> Server {
        Server::oj_dev_port(root, port, &[], &[])
    }

    /// `oj dev <root> --port <port> [args]` with extra environment variables:
    /// a second boot on the first one's port, with its cached extraction.
    pub fn oj_dev_port(root: &Path, port: u16, args: &[&str], env: &[(&str, &str)]) -> Server {
        let mut server = Server::spawn_oj_dev(root, port, args, env);
        server.wait_listening(Instant::now() + WAIT);
        server
    }

    /// [`Server::oj_dev_with`], running `on` as soon as the output shows
    /// `line`, before the server listens: a step that has to land mid-boot.
    pub fn oj_dev_at(root: &Path, env: &[(&str, &str)], line: &str, on: impl FnOnce()) -> Server {
        Server::oj_dev_at_with(root, env, line, |_| on())
    }

    /// [`Server::oj_dev_at`] with the server handed to the step, for its
    /// output so far.
    pub fn oj_dev_at_with(
        root: &Path,
        env: &[(&str, &str)],
        line: &str,
        on: impl FnOnce(&Server),
    ) -> Server {
        let mut server = Server::spawn_oj_dev(root, free_port(), &[], env);
        let deadline = Instant::now() + WAIT;
        while !server.output().contains(line) {
            server.assert_alive("oj dev", deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            listening_port(&server.output()).is_none(),
            "the server listened before {line:?}\n{}",
            server.output()
        );
        on(&server);
        server.wait_listening(deadline);
        server
    }

    fn spawn_oj_dev(root: &Path, port: u16, args: &[&str], env: &[(&str, &str)]) -> Server {
        Server::spawn(
            Command::new(env!("CARGO_BIN_EXE_oj"))
                .arg("dev")
                .arg(root)
                .args(["--port", &port.to_string()])
                .args(args)
                .envs(env.iter().copied())
                .current_dir(root),
        )
    }

    /// Waits for the port `oj dev` reports it listens on.
    fn wait_listening(&mut self, deadline: Instant) {
        self.port = loop {
            if let Some(port) = listening_port(&self.output()) {
                break port;
            }
            self.assert_alive("oj dev", deadline);
            std::thread::sleep(Duration::from_millis(50));
        };
    }

    /// `oj dev [args]` started in `cwd`, on the port it reports: for a root
    /// given as an argument, relative or through a symlink, or left to the
    /// directory oj starts in.
    pub fn oj_dev_in(cwd: &Path, args: &[&str]) -> Server {
        let mut server = Server::spawn(
            Command::new(env!("CARGO_BIN_EXE_oj"))
                .arg("dev")
                .args(args)
                .args(["--port", &free_port().to_string()])
                .current_dir(cwd),
        );
        let deadline = Instant::now() + WAIT;
        server.port = loop {
            if let Some(port) = listening_port(&server.output()) {
                break port;
            }
            server.assert_alive("oj dev", deadline);
            std::thread::sleep(Duration::from_millis(50));
        };
        server
    }

    /// `node dist/server.mjs` in `root`, once it listens.
    pub fn node_server(root: &Path) -> Server {
        let port = free_port();
        let mut server = Server::spawn(
            Command::new("node")
                .arg(root.join("dist/server.mjs"))
                .env("PORT", port.to_string())
                .current_dir(root),
        );
        server.port = port;
        let deadline = Instant::now() + WAIT;
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            server.assert_alive("node dist/server.mjs", deadline);
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    }

    fn spawn(cmd: &mut Command) -> Server {
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let stdout = child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>);
        let stderr = child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>);
        for stream in [stdout, stderr].into_iter().flatten() {
            let output = Arc::clone(&output);
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let mut out = output.lock().unwrap();
                    out.push_str(&line);
                    out.push('\n');
                }
            });
        }
        Server {
            child,
            port: 0,
            output,
        }
    }

    /// Panics (with the output) if the process exited or `deadline` passed
    /// before it was ready.
    fn assert_alive(&mut self, what: &str, deadline: Instant) {
        if let Ok(Some(status)) = self.child.try_wait() {
            panic!(
                "{what} exited before listening: {status}\n{}",
                self.output()
            );
        }
        assert!(
            Instant::now() < deadline,
            "{what} never listened\n{}",
            self.output()
        );
    }

    pub fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    /// The server process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Whether the output shows `needle` within a few seconds (a server logs
    /// an error after it answered).
    pub fn logs(&self, needle: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.output().contains(needle) {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }

    /// One HTTP/1.0 request: the status and the body. A connection refused
    /// or reset is retried until `WAIT` (a dev server can restart once early
    /// on), with the server's output in the panic if it never answers.
    pub fn request(&self, method: &str, path: &str, headers: &[(&str, String)]) -> (u16, String) {
        let (status, _, body) = self.fetch(method, path, headers);
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// [`Server::request`] with the response headers (lower-cased names) and
    /// the body's bytes.
    pub fn fetch(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
    ) -> (u16, Vec<(String, String)>, Vec<u8>) {
        // A `Host` among `headers` replaces the server's own.
        let host = if headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("host"))
        {
            String::new()
        } else {
            format!("Host: 127.0.0.1:{}\r\n", self.port)
        };
        let mut head =
            format!("{method} {path} HTTP/1.0\r\n{host}Connection: close\r\nContent-Length: 0\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let deadline = Instant::now() + WAIT;
        let response = loop {
            let attempt = (|| {
                let mut stream = TcpStream::connect(("127.0.0.1", self.port))?;
                stream.set_read_timeout(Some(WAIT))?;
                stream.write_all(head.as_bytes())?;
                let mut bytes = Vec::new();
                stream.read_to_end(&mut bytes)?;
                Ok::<_, std::io::Error>(bytes)
            })();
            match attempt {
                Ok(bytes) if !bytes.is_empty() => break bytes,
                result => assert!(
                    Instant::now() < deadline,
                    "{method} {path} got no response ({result:?})\n{}",
                    self.output()
                ),
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        let split = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap_or(response.len());
        let head = String::from_utf8_lossy(&response[..split]).into_owned();
        let body = response.get(split + 4..).unwrap_or_default().to_vec();
        let status = head
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let headers = head
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        (status, headers, body)
    }

    /// A server-function call the way Start's client makes it: a
    /// same-origin POST flagged `x-tsr-serverFn`.
    pub fn call(&self, id: &str) -> (u16, String) {
        self.request(
            "POST",
            &format!("/_serverFn/{id}"),
            &[("Origin", self.url("")), ("x-tsr-serverFn", "true".into())],
        )
    }
}

impl Drop for Server {
    /// SIGTERM first: oj stops the children it spawned (Start's bundler)
    /// on it, where a SIGKILL would orphan them.
    fn drop(&mut self) {
        // SAFETY: a signal to the child this test spawned and still owns.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The port in oj's `http://localhost:<port>/` banner line.
pub fn listening_port(output: &str) -> Option<u16> {
    let rest = &output[output.find("http://localhost:")? + "http://localhost:".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// `oj build <root>` on its own: no cache an earlier dev run left behind.
pub fn build(root: &Path) {
    let _ = std::fs::remove_dir_all(root.join(".oj-cache"));
    let out = Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("build")
        .arg(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "oj build failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// What a page's runtime knows of the client entry from its rows
/// (`registerGraph`, rolldown's dev runtime): each module's session number
/// and the engine's epoch, read off `{base}/@oj-start/client-entry.js`.
pub struct EntryGraph {
    pub nums: std::collections::HashMap<String, u32>,
    /// The entry chunk's own modules, the ones a page runs by loading it.
    pub local: Vec<String>,
    pub epoch: u32,
}

pub fn entry_graph(dev: &Server, base: &str) -> EntryGraph {
    let (status, entry) = dev.request("GET", &format!("{base}/@oj-start/client-entry.js"), &[]);
    assert_eq!(status, 200, "the client entry\n{}", dev.output());
    let mut nums = std::collections::HashMap::new();
    let mut local = Vec::new();
    let mut epoch = None;
    // One row set per chunk the entry inlines; the entry's own carries the
    // epoch. Read whitespace-free: the output is pretty-printed.
    let compact: String = entry.chars().filter(|c| !c.is_whitespace()).collect();
    for rows in compact.split("registerGraph(").skip(1) {
        let rows = rows.split("});").next().unwrap_or("");
        let list = |key: &str| -> Vec<String> {
            let Some(from) = rows.find(&format!("{key}:[")).map(|at| at + key.len() + 2) else {
                return Vec::new();
            };
            let to = from + rows[from..].find(']').unwrap();
            rows[from..to]
                .split(',')
                .filter(|s| !s.is_empty())
                // A JSON string (`"\u0000virtual"`), or a number.
                .map(|s| {
                    serde_json::from_str::<String>(s.trim())
                        .unwrap_or_else(|_| s.trim().to_string())
                })
                .collect()
        };
        let ids = list("ids");
        let ns = list("nums");
        for (id, n) in ids.iter().zip(ns.iter()) {
            nums.insert(id.clone(), n.parse().unwrap());
        }
        let local_count: usize = rows
            .find("localCount:")
            .map(|at| {
                rows[at + 11..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .and_then(|c| c.parse().ok())
            .unwrap_or(ids.len());
        local.extend(ids.into_iter().take(local_count));
        if epoch.is_none() {
            // A hex literal (`0x84fd624c`) or a decimal one, as the rows print it.
            epoch = rows.find("epoch:").and_then(|at| {
                let rest = &rows[at + 6..];
                let (digits, radix) = match rest.strip_prefix("0x") {
                    Some(hex) => (hex, 16),
                    None => (rest, 10),
                };
                let digits: String = digits.chars().take_while(char::is_ascii_hexdigit).collect();
                u32::from_str_radix(&digits, radix).ok()
            });
        }
    }
    EntryGraph {
        nums,
        local,
        epoch: epoch.unwrap_or_else(|| {
            panic!(
                "the entry's rows carry the engine's epoch: {}",
                &compact[..compact.len().min(600)]
            )
        }),
    }
}

/// A set of module numbers as a pull names it: a bitset, base64url without
/// padding, after the `b` prefix (rolldown's `HmrNumSet`).
pub fn num_set(nums: &[u32]) -> String {
    use base64::Engine as _;
    let mut bytes = vec![0u8; nums.iter().map(|n| *n as usize / 8 + 1).max().unwrap_or(0)];
    for n in nums {
        bytes[*n as usize / 8] |= 1 << (n % 8);
    }
    format!(
        "b{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

pub fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The query of a page's pull for the lazy roots `lazy` (hmr-runtime.js
/// `encodeHave`), from a page that ran the client entry's modules alone:
/// `s` the engine's epoch, `l` and `e` as sets of the numbers the entry's
/// rows give, `oj_l` the roots by id (what a dev server with no engine
/// reads) and `oj_c` the page's id. `g` is left out: the engine fills in the
/// generation of its last output. A root the rows give no number stays out
/// of `l`, as the page's runtime leaves it (it names only numbers it knows).
pub fn pull_query(graph: &EntryGraph, lazy: &[&str], client: &str) -> String {
    static NONCE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let nonce = NONCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let l: Vec<u32> = lazy
        .iter()
        .filter_map(|id| graph.nums.get(*id).copied())
        .collect();
    let e: Vec<u32> = graph
        .local
        .iter()
        .filter_map(|id| graph.nums.get(id).copied())
        .collect();
    let mut query = format!("s={}", graph.epoch);
    if !l.is_empty() {
        query.push_str(&format!("&l={}", num_set(&l)));
    }
    if !e.is_empty() {
        query.push_str(&format!("&e={}", num_set(&e)));
    }
    query.push_str(&format!("&n={nonce}"));
    if !lazy.is_empty() {
        let ids: Vec<String> = lazy.iter().map(|id| percent_encode(id)).collect();
        query.push_str(&format!("&oj_l={}", ids.join(",")));
    }
    query.push_str(&format!("&oj_c={}", percent_encode(client)));
    query
}

/// The url of a page's pull for `lazy` (see [`pull_query`]), under `base`.
pub fn pull_url(dev: &Server, base: &str, lazy: &[&str], client: &str) -> String {
    format!(
        "{base}/@oj-start/hmr/patch.js?{}",
        pull_query(&entry_graph(dev, base), lazy, client)
    )
}

/// A page's pull for `lazy`, as a page that ran the entry alone makes it.
pub fn pull(dev: &Server, lazy: &[&str]) -> (u16, String) {
    dev.request("GET", &pull_url(dev, "", lazy, "test"), &[])
}
