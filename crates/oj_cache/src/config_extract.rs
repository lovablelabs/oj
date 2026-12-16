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
    /// Every var the config or a plugin read (`process.env.X`, `"X" in
    /// process.env`), present then or not.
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

/// Session bookkeeping a shell, a terminal, a multiplexer, an editor, an agent
/// or a login rewrites from one prompt, pane, window or session to the next.
/// A config that copies the whole env, or spawns a child that inherits it,
/// takes these too, and the libraries a config loads read some by name
/// (`OLDPWD` and `TERM` among them, on a config that reads neither), so
/// keying on them would miss the cache on every launch from another
/// directory, shell, pane, editor window or agent session.
const SHELL_SESSION_VARS: [&str; 26] = [
    "_",
    "OLDPWD",
    "PWD",
    "SHLVL",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "WINDOWID",
    "SECURITYSESSIONID",
    "TMUX",
    "TMUX_PANE",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "SSH_TTY",
    "GPG_TTY",
    "XPC_SERVICE_NAME",
    "XPC_FLAGS",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_SESSION_ID",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
];
/// Families of the same kind, by prefix: an editor's per-window IPC handles,
/// a coding agent's per-session ids and sockets (`CLAUDE_CODE_SESSION_ID`),
/// a terminal's session handles. The bare `CLAUDECODE` and `CLAUDE_CODE` are
/// not under the prefix on purpose: tools detect an agent by them and change
/// their behaviour, so they key the entry as any var does.
const SHELL_SESSION_PREFIXES: [&str; 3] = ["VSCODE_", "CLAUDE_CODE_", "NEMO_SESSION"];
/// The two whose value a config can mean to read: `process.env.PWD ?? process.cwd()`
/// for a root or an output dir (the extractor pins `cwd`, not `PWD`), and the
/// shell's last argv. Read by name they key the entry; a copied or listed env
/// leaves them out with the rest.
const SESSION_VARS_A_CONFIG_MAY_MEAN: [&str; 2] = ["PWD", "_"];

/// Whether `k` is a session var a listed or copied env leaves out of the
/// digest: its value tells which shell or session launched oj.
fn session_var(k: &str) -> bool {
    SHELL_SESSION_VARS.contains(&k) || SHELL_SESSION_PREFIXES.iter().any(|p| k.starts_with(p))
}

/// Whether `k` is a session var a read by name (or a probe) leaves out too:
/// the libraries a config loads read these on their own, and none of them
/// tells the config anything about the app.
fn session_var_read(k: &str) -> bool {
    session_var(k) && !SESSION_VARS_A_CONFIG_MAY_MEAN.contains(&k)
}

impl EnvReads {
    /// The values of what the evaluation read, in `env`.
    fn digest(&self, env: &oj_env::Env) -> String {
        let session = session_var;
        let mut hasher = blake3::Hasher::new();
        // Copying the env reads every var by name too, and a library the
        // config loads reads a session var by name on its own.
        for name in self
            .names
            .iter()
            .filter(|n| !(self.enumerated && session(n)) && !session_var_read(n))
        {
            hasher.update(b"\0n");
            hasher.update(name.as_bytes());
            match env.var(name) {
                Some(v) => {
                    hasher.update(&[1]);
                    hasher.update(v.as_bytes());
                }
                None => {
                    hasher.update(&[0]);
                }
            }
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
        for (k, v) in env.vars().filter(|(k, _)| !session(k)) {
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
                eprintln!(
                    "oj: cache integrity: {{\"store\":\"config-extract\",\"entry\":{:?},\"error\":{:?}}}",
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
    // vars by name (`TERM_PROGRAM` in ansi-escapes, `OLDPWD` on a large app):
    // they say which shell launched oj, not what the config resolves to, so
    // another shell, pane, terminal or agent session hits the entry. A var the
    // config read that is not session bookkeeping still keys it, and so do
    // the two a config can mean to read (`PWD`, `_`) and the bare agent
    // detectors (`CLAUDECODE`), which are not under the agent prefix.
    #[test]
    fn a_session_var_the_config_read_does_not_key_the_entry() {
        let reads = EnvReads {
            names: vec![
                "OLDPWD".into(),
                "TERM".into(),
                "TERM_PROGRAM".into(),
                "CLAUDE_CODE_SESSION_ID".into(),
                "NEMO_SESSION".into(),
                "PWD".into(),
                "CLAUDECODE".into(),
                "OJ_TEST_EXTRACT_API_URL".into(),
            ],
            probed: vec!["TMUX".into(), "PWD".into()],
            ..Default::default()
        };
        let base = reads.digest(&env_with(&[]));
        for name in [
            "OLDPWD",
            "TERM",
            "TERM_PROGRAM",
            "CLAUDE_CODE_SESSION_ID",
            "NEMO_SESSION",
            "TMUX",
        ] {
            assert_eq!(
                base,
                reads.digest(&env_with(&[(name, "another-session")])),
                "{name}: a shell, terminal or agent session var changed"
            );
        }
        for name in ["OJ_TEST_EXTRACT_API_URL", "PWD", "CLAUDECODE"] {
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

    // A config that copied the whole env (`loadEnv(mode, dir, "")`) keys on
    // every var but the shell's own session bookkeeping.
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
            hit(&env_with(&[("TMUX_PANE", "%7")])).is_some(),
            "a session var"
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
