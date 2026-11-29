//! The app's env as Vite resolves it, for one root and mode.

use std::path::Path;

use crate::defines::has_prefix;
use crate::{
    import_meta_env_defines_with, load_parsed_with, resolve_node_env_from, with_process_env, Env,
    LoadedEnv,
};

/// The `.env` files of one root and mode, the NODE_ENV they resolve to, and
/// the prefixes that decide which vars reach client code.
#[derive(Debug, Clone)]
pub struct AppEnv {
    mode: String,
    loaded: Vec<(String, String)>,
    prefixes: Vec<String>,
    node_env: String,
}

impl AppEnv {
    /// `default_node_env` is the command's: `production` for build,
    /// `development` for serve.
    pub fn resolve(
        env: &Env,
        dir: &Path,
        mode: &str,
        prefixes: Vec<String>,
        default_node_env: &str,
    ) -> Self {
        Self::resolve_in(env, Some(dir), mode, prefixes, default_node_env)
    }

    /// [`Self::resolve`] with the env directory as Vite resolves `envDir`:
    /// `None` is `envDir: false`, under which no `.env` file is read at all
    /// (env.ts getEnvFilesForMode), so NODE_ENV is the shell's or the
    /// command's default.
    pub fn resolve_in(
        env: &Env,
        env_dir: Option<&Path>,
        mode: &str,
        prefixes: Vec<String>,
        default_node_env: &str,
    ) -> Self {
        let LoadedEnv {
            vars: loaded,
            node_env: file_node_env,
        } = env_dir
            .map(|dir| load_parsed_with(env, dir, mode))
            .unwrap_or_default();
        // Vite's loadEnv writes the files' NODE_ENV into VITE_USER_NODE_ENV
        // only when the shell left it undefined (`process.env.VITE_USER_NODE_ENV
        // === undefined`), so a shell VITE_USER_NODE_ENV is what config.ts
        // then reads in place of the files' value.
        let node_env = resolve_node_env_from(
            env.knobs.node_env.as_deref(),
            env.knobs
                .vite_user_node_env
                .as_deref()
                .or(file_node_env.as_deref()),
            default_node_env,
        );
        AppEnv {
            mode: mode.to_string(),
            loaded,
            prefixes,
            node_env,
        }
    }

    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub fn node_env(&self) -> &str {
        &self.node_env
    }

    pub fn is_production(&self) -> bool {
        self.node_env == "production"
    }

    /// The vars the `.env` files define.
    pub fn loaded(&self) -> &[(String, String)] {
        &self.loaded
    }

    pub fn prefixes(&self) -> &[String] {
        &self.prefixes
    }

    pub fn has_prefix(&self, key: &str) -> bool {
        has_prefix(key, &self.prefix_refs())
    }

    fn prefix_refs(&self) -> Vec<&str> {
        self.prefixes.iter().map(String::as_str).collect()
    }

    /// The prefixed vars client code sees: the `.env` files, then the process
    /// env, then `delta` (env changes made by plugin `config()` hooks).
    pub fn exposed_vars(&self, env: &Env, delta: &[(String, String)]) -> Vec<(String, String)> {
        let process = env
            .vars()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .chain(delta.iter().cloned());
        with_process_env(self.loaded.clone(), process, &self.prefix_refs())
    }

    /// The `import.meta.env.*` defines (DEV/PROD follow NODE_ENV).
    pub fn import_meta_env_defines(
        &self,
        env: &Env,
        delta: &[(String, String)],
        base_url: &str,
        ssr: bool,
    ) -> Vec<(String, String)> {
        import_meta_env_defines_with(
            &self.exposed_vars(env, delta),
            &self.mode,
            !self.is_production(),
            base_url,
            &self.prefix_refs(),
            ssr,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in files {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        dir
    }

    #[test]
    fn files_then_process_then_plugin_delta() {
        let dir = dir_with(&[(".env", "VITE_A=file\nVITE_B=file\nSECRET=x\n")]);
        let env = Env::from_vars([("VITE_B", "shell"), ("VITE_C", "shell"), ("OTHER", "y")]);
        let app = AppEnv::resolve(
            &env,
            dir.path(),
            "development",
            vec!["VITE_".into()],
            "development",
        );
        let delta = [("VITE_C".to_string(), "plugin".to_string())];
        let vars = app.exposed_vars(&env, &delta);
        assert_eq!(
            vars,
            [
                ("SECRET", "x"),
                ("VITE_A", "file"),
                ("VITE_B", "shell"),
                ("VITE_C", "plugin")
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
        assert!(!app.is_production());
    }

    #[test]
    fn node_env_comes_from_the_snapshot_then_the_files() {
        let dir = dir_with(&[(".env", "NODE_ENV=development\n")]);
        let shell = Env::from_vars([("NODE_ENV", "production")]);
        let app = AppEnv::resolve(&shell, dir.path(), "production", vec![], "production");
        assert_eq!(app.node_env(), "production", "the shell wins");
        let none = Env::from_vars(Vec::<(String, String)>::new());
        let app = AppEnv::resolve(&none, dir.path(), "production", vec![], "production");
        assert_eq!(app.node_env(), "development", ".env NODE_ENV=development");
    }

    /// Vite reads the file's NODE_ENV before dotenv-expand runs (env.ts sets
    /// VITE_USER_NODE_ENV from `parsed.NODE_ENV` first), so `NODE_ENV=${A}`
    /// is the literal `${A}` to it: not `development`, whatever `A` holds.
    #[test]
    fn node_env_is_the_files_raw_value_not_its_expansion() {
        let dir = dir_with(&[(".env", "NODE_ENV=${A}\nA=development\n")]);
        let none = Env::from_vars(Vec::<(String, String)>::new());
        let app = AppEnv::resolve(&none, dir.path(), "production", vec![], "production");
        assert_eq!(
            app.node_env(),
            "production",
            "the raw `${{A}}` is not `development`"
        );
        assert!(
            app.loaded()
                .contains(&("NODE_ENV".to_string(), "development".to_string())),
            "the expanded variable itself still reads as development"
        );
        let parsed = load_parsed_with(&none, dir.path(), "production");
        assert_eq!(parsed.node_env.as_deref(), Some("${A}"));
    }

    /// config.ts: `userNodeEnv = process.env.VITE_USER_NODE_ENV`, which
    /// loadEnv filled from the files only when the shell left it undefined.
    #[test]
    fn a_shell_vite_user_node_env_stands_in_for_the_files() {
        let dir = dir_with(&[(".env", "NODE_ENV=production\n")]);
        let shell = Env::from_vars([("VITE_USER_NODE_ENV", "development")]);
        let app = AppEnv::resolve(&shell, dir.path(), "production", vec![], "production");
        assert_eq!(
            app.node_env(),
            "development",
            "the shell's VITE_USER_NODE_ENV"
        );
        let empty = Env::from_vars([("VITE_USER_NODE_ENV", "")]);
        let dev = dir_with(&[(".env", "NODE_ENV=development\n")]);
        let app = AppEnv::resolve(&empty, dev.path(), "production", vec![], "production");
        assert_eq!(
            app.node_env(),
            "production",
            "an empty shell value is set (loadEnv leaves it) and not development"
        );
        let both = Env::from_vars([("NODE_ENV", "test"), ("VITE_USER_NODE_ENV", "development")]);
        let app = AppEnv::resolve(&both, dev.path(), "production", vec![], "production");
        assert_eq!(
            app.node_env(),
            "test",
            "a set NODE_ENV wins over everything"
        );
    }

    #[test]
    fn env_dir_false_reads_no_file() {
        let dir = dir_with(&[(".env", "VITE_A=file\nNODE_ENV=development\n")]);
        let env = Env::from_vars([("VITE_B", "shell")]);
        let app = AppEnv::resolve_in(&env, None, "production", vec!["VITE_".into()], "production");
        assert!(app.loaded().is_empty(), "no env file is read");
        assert_eq!(app.node_env(), "production", "the command's default stands");
        assert_eq!(
            app.exposed_vars(&env, &[]),
            vec![("VITE_B".to_string(), "shell".to_string())],
            "the process env still reaches client code"
        );
        let with = AppEnv::resolve_in(
            &env,
            Some(dir.path()),
            "production",
            vec!["VITE_".into()],
            "production",
        );
        assert_eq!(
            with.node_env(),
            "development",
            "the same files read through Some"
        );
    }

    #[test]
    fn the_process_snapshot_is_taken_once() {
        let first = crate::init() as *const Env;
        assert_eq!(first, crate::get() as *const Env);
        assert_eq!(
            first,
            crate::init() as *const Env,
            "a second init never replaces it"
        );
    }
}
