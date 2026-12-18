// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! A TCP proxy that leaves WebSocket connections half-open, or refuses every
//! connection, on demand; shared by the dev socket keepalive and reconnect
//! tests (oj_server's SPA client, oj's Start client). Each test crate uses
//! a part of it.
#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// A TCP proxy to oj that can leave its open WebSocket connections
/// half-open: [`SilentProxy::silence`] makes each one drop what either end
/// sends and never close, as a connection lost on the way looks to both
/// ends. Plain HTTP connections always pass: the page's reload must work.
/// [`SilentProxy::refuse`] instead closes every connection, open or new,
/// as a dev server gone for good looks: each attempt to come back is
/// accepted and closed at once, and counted.
pub struct SilentProxy {
    pub port: u16,
    /// Bumped by `silence`: a socket opened under an older one is dead.
    generation: Arc<AtomicU64>,
    refusing: Arc<AtomicBool>,
    /// Connections accepted since `refuse`.
    accepted: Arc<AtomicU64>,
    relays: Arc<Mutex<Vec<JoinHandle<()>>>>,
    task: JoinHandle<()>,
}

impl Drop for SilentProxy {
    fn drop(&mut self) {
        self.task.abort();
        for relay in self.relays.lock().unwrap().drain(..) {
            relay.abort();
        }
    }
}

impl SilentProxy {
    pub async fn start(upstream: u16) -> SilentProxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let generation = Arc::new(AtomicU64::new(0));
        let refusing = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicU64::new(0));
        let relays: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let task = tokio::spawn({
            let generation = Arc::clone(&generation);
            let refusing = Arc::clone(&refusing);
            let accepted = Arc::clone(&accepted);
            let relays = Arc::clone(&relays);
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    // Under the lock `refuse` takes: a connection accepted as
                    // the server goes is either refused or in the list it
                    // drains, never between the two.
                    let mut relays = relays.lock().unwrap();
                    if refusing.load(Ordering::SeqCst) {
                        accepted.fetch_add(1, Ordering::SeqCst);
                        drop(client);
                        continue;
                    }
                    let relay = tokio::spawn(relay(client, upstream, Arc::clone(&generation)));
                    relays.retain(|relay| !relay.is_finished());
                    relays.push(relay);
                }
            }
        });
        SilentProxy {
            port,
            generation,
            refusing,
            accepted,
            relays,
            task,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Every WebSocket open now goes silent, both ways, for good.
    pub fn silence(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// The server is gone: every connection open now is closed, and every
    /// one made from now on is closed at once, and counted ([`attempts`]).
    ///
    /// [`attempts`]: SilentProxy::attempts
    pub fn refuse(&self) {
        let mut relays = self.relays.lock().unwrap();
        self.refusing.store(true, Ordering::SeqCst);
        self.accepted.store(0, Ordering::SeqCst);
        for relay in relays.drain(..) {
            relay.abort();
        }
    }

    /// The server is back: connections pass again.
    pub fn restore(&self) {
        self.refusing.store(false, Ordering::SeqCst);
    }

    /// Connections accepted since [`refuse`](SilentProxy::refuse): what the
    /// page did to reach its server while it was gone.
    pub fn attempts(&self) -> u64 {
        self.accepted.load(Ordering::SeqCst)
    }
}

/// Carries one connection both ways until it ends, or until this task is
/// aborted, which closes both ends.
async fn relay(mut client: TcpStream, upstream: u16, generation: Arc<AtomicU64>) {
    let Ok(mut server) = TcpStream::connect(("127.0.0.1", upstream)).await else {
        return;
    };
    // The request's head says whether this connection is a WebSocket.
    let mut first = vec![0u8; 16 * 1024];
    let n = match client.read(&mut first).await {
        Ok(0) | Err(_) => return,
        Ok(n) => n,
    };
    let head = String::from_utf8_lossy(&first[..n]).to_ascii_lowercase();
    let socket = head.contains("upgrade: websocket");
    if server.write_all(&first[..n]).await.is_err() {
        return;
    }
    let born = generation.load(Ordering::SeqCst);
    let alive: Arc<dyn Fn() -> bool + Send + Sync> = if socket {
        let generation = Arc::clone(&generation);
        Arc::new(move || generation.load(Ordering::SeqCst) == born)
    } else {
        Arc::new(|| true)
    };
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = server.into_split();
    tokio::join!(
        pipe(client_read, server_write, Arc::clone(&alive)),
        pipe(server_read, client_write, alive)
    );
}

/// Copies `from` to `to` while `alive`; after, swallows what arrives and
/// holds `to` open forever: no byte, no close, no reset.
async fn pipe(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    alive: Arc<dyn Fn() -> bool + Send + Sync>,
) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if !alive() {
            continue;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
    if alive() {
        let _ = to.shutdown().await;
    } else {
        // The other end must not learn the connection is gone.
        let _hold = (from, to);
        std::future::pending::<()>().await;
    }
}
