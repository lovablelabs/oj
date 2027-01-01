// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::integrity;

pub struct ConfigExtractStore {
    dir: PathBuf,
    root: PathBuf,
    salt: String,
}

pub struct CachedExtract {
    pub output: String,
    pub stderr: String,
    /// The config file and everything it imported, as stamped for invalidation.
    pub deps: Vec<PathBuf>,
}

/// The env vars a config evaluation read, as the extractor recorded them.
/// Vite evaluates the config on every start, so a value it read then is an
/// input like any file the config imported.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EnvReads {
    /// Every var the config or a plugin read by name (`process.env.X`),
    /// present then or not. A copy's sweep (a spread) is `enumerated`, not
    /// a read of each; a walk that stopped short of a copy is.
    pub names: Vec<String>,
    /// The resolved `envPrefix`: Vite's loadEnv takes every process var that
    /// starts with one into `config.env`.
    pub prefixes: Vec<String>,
    /// The vars whose presence alone it asked (`"X" in process.env`).
    #[serde(default)]
    pub probed: Vec<String>,
    /// It listed the env's names (`Object.keys(process.env)`): a name
    /// coming or going is a change; a value counts once something reads it.
    #[serde(default)]
    pub listed: bool,
    /// It took every value: a child inherited the env, or the whole env
    /// went into the config.
    pub enumerated: bool,
}

use oj_env::{session_var, session_var_read, session_var_tested};

impl EnvReads {
    /// The values of what the evaluation read, in `env`.
    fn digest(&self, env: &oj_env::Env) -> String {
        let mut hasher = blake3::Hasher::new();
        // A library the config loads reads a session var by name on its own.
        // A copy of the env (a child inherited it, a spread) is `enumerated`,
        // not a read by name of each var: `names` holds what code read by
        // name, so `PWD` beside a copy keys the entry as it does alone.
        for name in self.names.iter().filter(|n| !session_var_read(n)) {
            hasher.update(b"\0n");
            hasher.update(name.as_bytes());
            match env.var(name) {
                // An SSH login's vars are tested, not used: present or not.
                Some(_) if session_var_tested(name) => {
                    hasher.update(&[1]);
                }
                Some(v) => {
                    hasher.update(&[1]);
                    hasher.update(v.as_bytes());
                }
                None => {
                    hasher.update(&[0]);
                }
            };
        }
        for name in self.probed.iter().filter(|n| !session_var_read(n)) {
            hasher.update(b"\0p");
            hasher.update(name.as_bytes());
            hasher.update(&[env.var(name).is_some() as u8]);
        }
        let valued = |k: &str| {
            self.enumerated
                || self
                    .prefixes
                    .iter()
                    .any(|p| !p.is_empty() && k.starts_with(p))
        };
        for (k, v) in env.vars().filter(|(k, _)| !session_var(k)) {
            if valued(k) {
                hasher.update(b"\0l");
                hasher.update(k.as_bytes());
                hasher.update(&[0]);
                hasher.update(v.as_bytes());
            } else if self.listed {
                hasher.update(b"\0k");
                hasher.update(k.as_bytes());
            }
        }
        hasher.finalize().to_hex().to_string()
    }
}

#[derive(Serialize, Deserialize)]
struct EnvStamp {
    reads: EnvReads,
    digest: String,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    env_epoch: String,
    env: EnvStamp,
    files: Vec<FileStamp>,
    output: String,
    stderr: String,
}

#[derive(Serialize, Deserialize)]
struct FileStamp {
    path: String,
    digest: String,
}

impl FileStamp {
    fn of(path: &Path) -> Self {
        Self {
            path: path.display().to_string(),
            digest: file_digest(path),
        }
    }
}

impl ConfigExtractStore {
    pub fn new(root: &Path, salt: &str) -> Self {
        Self {
            dir: crate::cache_root(root).join("config-extract"),
            root: root.to_path_buf(),
            salt: salt.to_string(),
        }
    }

    pub fn lookup(&self, config: &Path, command: &str, mode: &str) -> Option<CachedExtract> {
        self.lookup_in(oj_env::get(), config, command, mode)
    }

    /// [`Self::lookup`] with the process env given as `env`.
    pub fn lookup_in(
        &self,
        env: &oj_env::Env,
        config: &Path,
        command: &str,
        mode: &str,
    ) -> Option<CachedExtract> {
        let path = self.entry_path(config, command, mode);
        if !path.exists() {
            return None;
        }
        let payload = match integrity::read_self_verified(&path) {
            Ok(p) => p,
            Err(e) => {
                oj_env::log_warn!(
                    "cache",
                    "integrity: {{\"store\":\"config-extract\",\"entry\":{:?},\"error\":{:?}}}",
                    path.file_name().unwrap_or_default(),
                    e.to_string()
                );
                let _ = fs::remove_file(&path);
                return None;
            }
        };
        let entry: Entry = integrity::parse_json_or_remove(&path, &payload)?;
        if !self.is_fresh(env, &entry) {
            return None;
        }
        Some(CachedExtract {
            deps: entry.files.iter().map(|f| PathBuf::from(&f.path)).collect(),
            output: entry.output,
            stderr: entry.stderr,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn store(
        &self,
        config: &Path,
        command: &str,
        mode: &str,
        deps: &[PathBuf],
        env_reads: &EnvReads,
        output: &str,
        stderr: &str,
    ) {
        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let mut files: Vec<PathBuf> = Vec::with_capacity(deps.len() + 1);
        files.push(config.to_path_buf());
        files.extend(deps.iter().cloned());
        files.sort();
        files.dedup();
        let mut reads = env_reads.clone();
        reads.names.sort();
        reads.names.dedup();
        reads.probed.sort();
        reads.probed.dedup();
        let entry = Entry {
            env_epoch: env_epoch(&self.root),
            env: EnvStamp {
                digest: reads.digest(oj_env::get()),
                reads,
            },
            files: files.iter().map(|p| FileStamp::of(p)).collect(),
            output: output.to_string(),
            stderr: stderr.to_string(),
        };
        let path = self.entry_path(config, command, mode);
        let _ =
            integrity::write_self_verified(&path, &serde_json::to_vec(&entry).unwrap_or_default());
    }

    /// Drops the entry for `config`, `command` and `mode`: the next read
    /// evaluates the config again.
    pub fn forget(&self, config: &Path, command: &str, mode: &str) {
        let _ = fs::remove_file(self.entry_path(config, command, mode));
    }

    /// An entry holds while the env epoch matches, the env vars the config
    /// read hold the values they had, and every stamped file (config plus its
    /// imports) still has the recorded digest.
    fn is_fresh(&self, env: &oj_env::Env, entry: &Entry) -> bool {
        entry.env_epoch == env_epoch_in(env, &self.root)
            && entry.env.reads.digest(env) == entry.env.digest
            && entry
                .files
                .iter()
                .all(|f| file_digest(Path::new(&f.path)) == f.digest)
    }

    fn entry_path(&self, config: &Path, command: &str, mode: &str) -> PathBuf {
        let key = crate::hash_nul_joined(&[
            self.salt.as_bytes(),
            config.as_os_str().as_encoded_bytes(),
            command.as_bytes(),
            mode.as_bytes(),
        ]);
        self.dir.join(format!("{}.json", key.to_hex()))
    }
}

use integrity::file_digest;

fn env_epoch(root: &Path) -> String {
    env_epoch_in(oj_env::get(), root)
}

fn env_epoch_in(env: &oj_env::Env, root: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    // A present file feeds name+content and an absent one feeds nothing, so
    // create and delete both change the epoch.
    for name in [
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lockb",
        "package.json",
        ".env",
        ".env.local",
        ".env.development",
        ".env.development.local",
        // Read by @cloudflare/vite-plugin's config hook, outside the
        // config-import graph, so a wrangler edit can flip its verdict with no
        // vite.config change. (.dev.vars is read later, not in that hook.)
        "wrangler.jsonc",
        "wrangler.json",
        "wrangler.toml",
    ] {
        if let Ok(bytes) = fs::read(root.join(name)) {
            hasher.update(name.as_bytes());
            hasher.update(&[0]);
            hasher.update(&bytes);
        }
    }
    // Keyed whether or not the config read them: `VITE_*` and NODE_ENV,
    // which Vite's own resolve reads (`VITE_USER_NODE_ENV`, the mode's
    // NODE_ENV) outside the reads the extractor records (the entry path's
    // salt keys them too, `extraction_env_hash`). Every other var is
    // stamped by name and value when the evaluation read it (`EnvReads`):
    // one it never read must not key the entry, or a host that sets a fresh
    // value under some prefix on every start misses the cache on every start.
    // Env::vars() is sorted by name, as the old explicit sort was.
    let env = env
        .vars()
        .filter(|(k, _)| k.starts_with("VITE_") || *k == "NODE_ENV");
    for (k, v) in env {
        hasher.update(b"\0e");
        hasher.update(k.as_bytes());
        hasher.update(&[0]);
        hasher.update(v.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oj-config-extract-test-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrip_hits_until_a_dep_changes() {
        let root = temp_root("roundtrip");
        let config = root.join("vite.config.ts");
        let dep = root.join("plugin.ts");
        fs::write(&config, "import './plugin'").unwrap();
        fs::write(&dep, "export const x = 1").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        assert!(store.lookup(&config, "serve", "development").is_none());
        store.store(
            &config,
            "serve",
            "development",
            std::slice::from_ref(&dep),
            &EnvReads::default(),
            r#"{"base":"/"}"#,
            "warn\n",
        );
        let hit = store.lookup(&config, "serve", "development").unwrap();
        assert_eq!(hit.output, r#"{"base":"/"}"#);
        assert_eq!(hit.stderr, "warn\n");
        fs::write(&dep, "export const x = 2").unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
    }

    #[test]
    fn config_edit_invalidates() {
        let root = temp_root("config-edit");
        let config = root.join("vite.config.ts");
        fs::write(&config, "a").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        assert!(store.lookup(&config, "serve", "development").is_some());
        fs::write(&config, "b").unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
    }

    #[test]
    fn lockfile_and_env_file_changes_invalidate() {
        let root = temp_root("epoch");
        let config = root.join("vite.config.ts");
        fs::write(&config, "a").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        assert!(store.lookup(&config, "serve", "development").is_some());
        fs::write(root.join("pnpm-lock.yaml"), "lock").unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        assert!(store.lookup(&config, "serve", "development").is_some());
        fs::write(root.join(".env.local"), "VITE_X=1").unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
    }

    #[test]
    fn env_epoch_keys_on_the_listed_vars_only() {
        let root = temp_root("env-vars");
        let of = |vars: &[(&str, &str)]| {
            env_epoch_in(&oj_env::Env::from_vars(vars.iter().copied()), &root)
        };
        let base = of(&[]);
        assert_eq!(base, of(&[("UNRELATED", "1")]));
        for var in ["VITE_X", "NODE_ENV"] {
            assert_ne!(base, of(&[(var, "1")]), "{var} must be in the key");
        }
        // Stamped only when the config read them: a_var_the_config_read_keys_the_entry.
        for var in ["LOVABLE_X", "LOVBOX_X", "TSS_X", "CI", "ANALYZE"] {
            assert_eq!(base, of(&[(var, "1")]), "{var} must not be in the key");
        }
    }

    // A wrangler config is read by the Cloudflare plugin's config hook, not
    // imported by vite.config, so it must be in the key: every transition
    // (create, edit, delete) is a miss.
    #[test]
    fn wrangler_config_changes_invalidate() {
        let root = temp_root("wrangler");
        let config = root.join("vite.config.ts");
        fs::write(&config, "a").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        assert!(store.lookup(&config, "serve", "development").is_some());
        // Absent -> present.
        fs::write(root.join("wrangler.jsonc"), r#"{ "name": "app" }"#).unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        assert!(store.lookup(&config, "serve", "development").is_some());
        // Content change (the broken-wrangler-then-fixed shape).
        fs::write(
            root.join("wrangler.jsonc"),
            r#"{ "name": "app", "main": "w.ts" }"#,
        )
        .unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        // Present -> absent.
        fs::remove_file(root.join("wrangler.jsonc")).unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        // The .toml spelling counts too.
        fs::write(root.join("wrangler.toml"), "name = \"app\"").unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
    }

    #[test]
    fn dep_deleted_invalidates() {
        let root = temp_root("dep-del");
        let config = root.join("vite.config.ts");
        let dep = root.join("plugin.ts");
        fs::write(&config, "a").unwrap();
        fs::write(&dep, "b").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        store.store(
            &config,
            "serve",
            "development",
            std::slice::from_ref(&dep),
            &EnvReads::default(),
            "{}",
            "",
        );
        assert!(store.lookup(&config, "serve", "development").is_some());
        fs::remove_file(&dep).unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
    }

    #[test]
    fn corrupt_entry_is_dropped_not_served() {
        let root = temp_root("corrupt");
        let config = root.join("vite.config.ts");
        fs::write(&config, "a").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        let path = store.entry_path(&config, "serve", "development");
        fs::write(&path, b"{ not json").unwrap();
        assert!(store.lookup(&config, "serve", "development").is_none());
        assert!(!path.exists(), "corrupt entry must be removed");
    }

    #[test]
    fn salt_and_command_and_mode_separate_entries() {
        let root = temp_root("salt");
        let config = root.join("vite.config.ts");
        fs::write(&config, "a").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            "{}",
            "",
        );
        assert!(ConfigExtractStore::new(&root, "s2")
            .lookup(&config, "serve", "development")
            .is_none());
        assert!(store.lookup(&config, "build", "development").is_none());
        assert!(store.lookup(&config, "serve", "production").is_none());
    }

    #[test]
    fn flipped_byte_is_a_miss_and_recomputes() {
        let root = temp_root("flip");
        let config = root.join("vite.config.ts");
        fs::write(&config, "a").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            r#"{"base":"/x"}"#,
            "",
        );
        let path = store.entry_path(&config, "serve", "development");

        // Same-size, single-byte flip inside the payload.
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(&path, &bytes).unwrap();

        assert!(
            store.lookup(&config, "serve", "development").is_none(),
            "flipped byte must be a miss, never wrong output"
        );
        assert!(!path.exists(), "corrupt entry must be removed");

        store.store(
            &config,
            "serve",
            "development",
            &[],
            &EnvReads::default(),
            r#"{"base":"/x"}"#,
            "",
        );
        let hit = store.lookup(&config, "serve", "development").unwrap();
        assert_eq!(hit.output, r#"{"base":"/x"}"#);
    }

    /// The process env with `vars` set over it.
    fn env_with(vars: &[(&str, &str)]) -> oj_env::Env {
        let mut all: Vec<(String, String)> = oj_env::get()
            .vars()
            .filter(|(k, _)| !vars.iter().any(|(n, _)| n == k))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        all.extend(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        oj_env::Env::from_vars(all)
    }

    fn stored_with(label: &str, reads: EnvReads) -> (ConfigExtractStore, PathBuf) {
        let root = temp_root(label);
        let config = root.join("vite.config.ts");
        fs::write(&config, "a").unwrap();
        let store = ConfigExtractStore::new(&root, "s1");
        store.store(&config, "serve", "development", &[], &reads, "{}", "");
        (store, config)
    }

    // Vite evaluates the config on every start, so a var it read is an input:
    // another value, or the var appearing, is a miss; vars it never read are
    // not.
    #[test]
    fn a_var_the_config_read_keys_the_entry() {
        let reads = EnvReads {
            names: vec!["OJ_TEST_EXTRACT_API_URL".into()],
            ..Default::default()
        };
        let (store, config) = stored_with("env-read", reads);
        let hit = |env: &oj_env::Env| store.lookup_in(env, &config, "serve", "development");
        assert!(hit(&env_with(&[])).is_some());
        assert!(
            hit(&env_with(&[("OJ_TEST_EXTRACT_API_URL", "https://b")])).is_none(),
            "a var the config read appeared"
        );
        assert!(
            hit(&env_with(&[("LOVABLE_OJ_TEST_UNREAD", "1")])).is_some(),
            "a var the config never read does not key the entry, whatever its prefix"
        );
    }

    // A library the config loads reads the shell's or the terminal's session
    // vars by name (supports-color reads `TERM`): they say which shell
    // launched oj, not what the config resolves to, so on a config that never
    // copied the env another shell, pane, terminal or agent session hits the
    // entry. A var the config read that is not session bookkeeping still keys
    // it, and so do the ones a config can mean to read (`PWD`, `_`; an SSH
    // login's `SSH_CONNECTION` by presence), the bare agent detectors (`CLAUDECODE`),
    // which are not under the agent prefix and which a config or plugin
    // branches on by hand (Vite's own detection reads from a toolchain frame,
    // never recorded), and `TERM_PROGRAM`, which that detection reads.
    #[test]
    fn a_session_var_the_config_read_does_not_key_the_entry() {
        let reads = EnvReads {
            names: vec![
                "OLDPWD".into(),
                "TERM".into(),
                "CLAUDE_CODE_SESSION_ID".into(),
                "CLAUDE_PID".into(),
                "KITTY_WINDOW_ID".into(),
                "PWD".into(),
                "SSH_CONNECTION".into(),
                "CLAUDECODE".into(),
                "TERM_PROGRAM".into(),
                "OJ_TEST_EXTRACT_API_URL".into(),
            ],
            probed: vec!["TMUX".into(), "PWD".into()],
            ..Default::default()
        };
        let base = reads.digest(&env_with(&[]));
        for name in [
            "OLDPWD",
            "TERM",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_PID",
            "KITTY_WINDOW_ID",
            "TMUX",
        ] {
            assert_eq!(
                base,
                reads.digest(&env_with(&[(name, "another-session")])),
                "{name}: a shell, terminal or agent session var changed"
            );
        }
        for name in [
            "OJ_TEST_EXTRACT_API_URL",
            "PWD",
            "CLAUDECODE",
            "TERM_PROGRAM",
        ] {
            assert_ne!(
                base,
                reads.digest(&env_with(&[(name, "another-value")])),
                "{name}: a var the config may mean to read"
            );
        }
        let (store, config) = stored_with("env-session-read", reads);
        let hit = |env: &oj_env::Env| store.lookup_in(env, &config, "serve", "development");
        assert!(hit(&env_with(&[])).is_some());
        assert!(hit(&env_with(&[
            ("OLDPWD", "/elsewhere"),
            ("TERM", "xterm-other")
        ]))
        .is_some());
        assert!(hit(&env_with(&[("OJ_TEST_EXTRACT_API_URL", "https://b")])).is_none());
    }

    // A read by name beside a copy of the env (`process.env.PWD` next to a
    // spread or `loadEnv`) keys the entry as it does alone; a library's
    // `TERM` does not, and the copy's own sweep is not a read by name.
    #[test]
    fn a_var_read_by_name_beside_a_copied_env_keys_the_entry() {
        let reads = EnvReads {
            names: vec!["PWD".into(), "TERM".into()],
            enumerated: true,
            ..Default::default()
        };
        let (store, config) = stored_with("env-copy-read", reads);
        let hit = |env: &oj_env::Env| store.lookup_in(env, &config, "serve", "development");
        assert!(hit(&env_with(&[])).is_some());
        assert!(hit(&env_with(&[("PWD", "/elsewhere")])).is_none());
        assert!(hit(&env_with(&[("TERM", "dumb"), ("_", "/usr/bin/bun")])).is_some());
    }

    // An SSH login's vars are tested (`open: !process.env.SSH_CONNECTION`),
    // and a library reads them at module scope (`is-in-ssh`): a read by name
    // keys the entry on their presence, as a probe does, not on a value that
    // changes with every login.
    #[test]
    fn an_ssh_login_s_var_read_by_name_keys_on_its_presence() {
        let reads = EnvReads {
            names: vec!["SSH_CONNECTION".into()],
            ..Default::default()
        };
        let login = |v: &str| reads.digest(&env_with(&[("SSH_CONNECTION", v)]));
        assert_eq!(
            login("10.0.0.2 4 10.0.0.1 22"),
            login("10.0.0.9 5 10.0.0.1 22"),
            "another login"
        );
        // The process may itself be an SSH login: then its absence is not on hand.
        if std::env::var_os("SSH_CONNECTION").is_none() {
            assert_ne!(
                reads.digest(&env_with(&[])),
                login("10.0.0.2 4 10.0.0.1 22")
            );
        }
    }

    // Vite's loadEnv takes every var under `envPrefix` into `config.env`.
    #[test]
    fn a_var_under_the_resolved_env_prefix_keys_the_entry() {
        let reads = EnvReads {
            prefixes: vec!["OJ_TEST_PUBLIC_".into()],
            ..Default::default()
        };
        let (store, config) = stored_with("env-prefix", reads);
        let hit = |env: &oj_env::Env| store.lookup_in(env, &config, "serve", "development");
        assert!(hit(&env_with(&[])).is_some());
        assert!(hit(&env_with(&[("OJ_TEST_PUBLIC_KEY", "k")])).is_none());
        assert!(hit(&env_with(&[("OJ_TEST_PRIVATE_KEY", "k")])).is_some());
    }

    // A config that copied the whole env (a child it spawned inherited it, a
    // spread, `loadEnv(mode, dir, "")`) keys on every var but the session
    // bookkeeping.
    #[test]
    fn an_enumerated_env_keys_every_var_but_the_shell_session() {
        let reads = EnvReads {
            enumerated: true,
            ..Default::default()
        };
        let (store, config) = stored_with("env-enum", reads);
        let hit = |env: &oj_env::Env| store.lookup_in(env, &config, "serve", "development");
        assert!(hit(&env_with(&[])).is_some());
        assert!(hit(&env_with(&[("OJ_TEST_ANY", "1")])).is_none());
        assert!(hit(&env_with(&[("OLDPWD", "/elsewhere"), ("SHLVL", "9")])).is_some());
        // Another terminal, another agent session: the same launch elsewhere.
        assert!(hit(&env_with(&[
            ("TERM", "dumb"),
            ("COLORTERM", "truecolor"),
            ("CLAUDE_CODE_SESSION_ID", "b7e1"),
            ("CLAUDE_PID", "4242"),
        ]))
        .is_some());
        // The agent detectors and the terminal program are identity, keyed
        // (another value: an agent may have set the var in this process).
        assert!(hit(&env_with(&[("CLAUDECODE", "another-agent")])).is_none());
        assert!(hit(&env_with(&[("TERM_PROGRAM", "kiro")])).is_none());
        // An SSH login is session bookkeeping to a child, left out.
        assert!(hit(&env_with(&[("SSH_CONNECTION", "10.0.0.2 4 10.0.0.1 22")])).is_some());
        // A pane, an agent socket, an editor window: the same launch elsewhere.
        assert!(hit(&env_with(&[
            ("TMUX_PANE", "%7"),
            ("SSH_AUTH_SOCK", "/tmp/ssh-x/agent.2"),
            ("VSCODE_IPC_HOOK_CLI", "/tmp/vscode-ipc-b.sock"),
            ("GPG_TTY", "/dev/ttys003"),
        ]))
        .is_some());
    }

    // `Object.keys(process.env)` shows the names: a name coming or going is a
    // change, another value behind a name nothing read is not.
    #[test]
    fn a_listed_env_keys_on_its_names_not_their_values() {
        let reads = EnvReads {
            listed: true,
            ..Default::default()
        };
        let (store, config) = stored_with("env-listed", reads);
        let hit = |env: &oj_env::Env| store.lookup_in(env, &config, "serve", "development");
        assert!(hit(&env_with(&[])).is_some());
        assert!(
            hit(&env_with(&[("OJ_TEST_ANY", "1")])).is_none(),
            "a name appeared"
        );
        assert!(
            hit(&env_with(&[("PATH", "/elsewhere/bin")])).is_some(),
            "a value nothing read changed"
        );
        assert!(
            hit(&env_with(&[
                ("TMUX_PANE", "%7"),
                ("CLAUDE_CODE_CHILD_SESSION", "1")
            ]))
            .is_some(),
            "a session var, a session-prefixed name"
        );
    }

    // `"X" in process.env` asks whether it is there, not what it holds.
    #[test]
    fn a_var_the_config_probed_keys_on_its_presence() {
        let reads = EnvReads {
            probed: vec!["OJ_TEST_EXTRACT_FLAG".into()],
            ..Default::default()
        };
        let (store, config) = stored_with("env-probed", reads.clone());
        let hit = |env: &oj_env::Env| store.lookup_in(env, &config, "serve", "development");
        assert!(hit(&env_with(&[])).is_some());
        assert!(
            hit(&env_with(&[("OJ_TEST_EXTRACT_FLAG", "")])).is_none(),
            "it appeared"
        );
        // Present, its value is not in the key.
        let one = reads.digest(&env_with(&[("OJ_TEST_EXTRACT_FLAG", "1")]));
        assert_eq!(
            one,
            reads.digest(&env_with(&[("OJ_TEST_EXTRACT_FLAG", "2")]))
        );
        assert_ne!(one, reads.digest(&env_with(&[])), "it went away");
    }
}
