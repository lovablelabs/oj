use super::*;

pub(crate) type DirCache = std::collections::HashMap<
    PathBuf,
    std::sync::Arc<std::collections::HashMap<std::ffi::OsString, bool>>,
>;

/// Whether a cached module imports a plugin-served virtual: a filesystem-path
/// import with no file on disk, checked both root-relative and absolute. Such
/// a module's transform produced in-memory plugin state a warm start loses,
/// so it is re-transformed.
pub(crate) fn imports_a_plugin_virtual(
    imports: &[String],
    root: &Path,
    workspace: &Path,
    dir_cache: &Mutex<DirCache>,
) -> bool {
    imports.iter().any(|imp| {
        let p = imp.split('?').next().unwrap_or(imp);
        // An in-workspace file outside the root is named relative to the
        // workspace that compiled it; the reader's workspace may be laid
        // out otherwise (a hoisted vs an isolated install), so the file
        // must be where this server would look for it.
        if let Some(rel) = p.strip_prefix("/@fs/@mono/") {
            return !is_file_cached(dir_cache, &workspace.join(rel));
        }
        if !p.starts_with('/') || p.starts_with("/@") || p.contains("://") {
            return false;
        }
        let as_root = root.join(p.trim_start_matches('/'));
        if is_file_cached(dir_cache, &as_root) {
            return false;
        }
        !is_file_cached(dir_cache, Path::new(p))
    })
}

pub(crate) fn is_file_cached(cache: &Mutex<DirCache>, path: &Path) -> bool {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return path.is_file();
    };
    if let Some(entries) = cache.lock().unwrap().get(dir) {
        return entries.get(name).copied().unwrap_or(false);
    }
    let mut map = std::collections::HashMap::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let is_file = match e.file_type() {
                Ok(ft) if ft.is_file() => true,
                Ok(ft) if ft.is_symlink() => e.path().is_file(),
                _ => false,
            };
            map.insert(e.file_name(), is_file);
        }
    }
    let arc = std::sync::Arc::new(map);
    let result = arc.get(name).copied().unwrap_or(false);
    cache.lock().unwrap().insert(dir.to_path_buf(), arc);
    result
}

/// Asset queries that pass through to the resolved URL unchanged.
const PASSTHROUGH_QUERIES: &[&str] = &[
    "url",
    "raw",
    "inline",
    "worker",
    "sharedworker",
    "init",
    "react",
    "no-inline",
];

/// Where an import sits: its directory, and its file when known (tsconfig
/// `paths` check the file as Vite does).
#[derive(Clone, Copy)]
pub(crate) struct Importer<'a> {
    pub dir: &'a Path,
    pub file: Option<&'a Path>,
}

impl<'a> Importer<'a> {
    pub fn dir(dir: &'a Path) -> Importer<'a> {
        Importer { dir, file: None }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rewrite_specifier(
    root: &Path,
    public_dir: Option<&Path>,
    from: Importer<'_>,
    resolver: &OjResolver,
    fs_allow: &Mutex<std::collections::HashSet<PathBuf>>,
    dir_cache: &Mutex<DirCache>,
    spec: &str,
    css_import_marker: bool,
) -> Option<String> {
    let rewritten = rewrite_specifier_inner(
        root,
        public_dir,
        from,
        resolver,
        fs_allow,
        dir_cache,
        spec,
        css_import_marker,
    );
    match rewritten {
        Some(url) => Some(mark_no_inline_import(url)),
        // A root-relative url is servable as written and stays so, unless
        // it takes a mark: the one a relative import of the same file takes
        // (`?import` on a stylesheet, `?url` on an asset) when it names a
        // file under the root, as Vite's resolver finds it there and its
        // import analysis marks the import like any other; else the
        // `?no-inline` mark alone.
        None if spec.starts_with('/') && !spec.starts_with("//") => {
            if !spec.contains(['?', '#']) {
                let file = root.join(&spec[1..]);
                if is_file_cached(dir_cache, &file) {
                    let marked = mark_css_import(root, spec.to_string(), &file, css_import_marker);
                    if marked != spec {
                        return Some(marked);
                    }
                }
            }
            let marked = mark_no_inline_import(spec.to_string());
            (marked != spec).then_some(marked)
        }
        None => None,
    }
}

/// Vite's importAnalysis marks every import that is not a script or a
/// stylesheet `?import` (isExplicitImportRequired). The server reads the
/// asset queries (`?url`, `?raw`, `?inline`, a worker's) as marks of their
/// own, but `?no-inline` is the one query the url a module exports keeps
/// (fileToDevUrl), so an import whose only asset query is `no-inline` takes
/// the mark, in every spelling (`?no-inline=1`, `?no-inline&v=2`) and however
/// it was resolved (relative, aliased, root-absolute, a public url): the
/// server tells it from the `<img src>` fetch of that url by the mark alone
/// where the browser sends no fetch metadata.
fn mark_no_inline_import(url: String) -> String {
    let query = url.split_once('?').map(|(_, q)| q);
    let marked = query.is_some_and(|q| q.split('&').any(|kv| kv == "import"));
    if marked || explicit_asset_kind(query).is_some() || query_asset_kind(query).is_none() {
        return url;
    }
    format!("{url}&import")
}

#[allow(clippy::too_many_arguments)]
fn rewrite_specifier_inner(
    root: &Path,
    public_dir: Option<&Path>,
    from: Importer<'_>,
    resolver: &OjResolver,
    fs_allow: &Mutex<std::collections::HashSet<PathBuf>>,
    dir_cache: &Mutex<DirCache>,
    spec: &str,
    css_import_marker: bool,
) -> Option<String> {
    let (dir, importer) = (from.dir, from.file);
    if spec.starts_with('/') {
        return rewrite_absolute(root, fs_allow, dir_cache, spec)
            .or_else(|| mark_public_asset_import(root, public_dir, dir_cache, spec));
    }
    if spec.contains("://") {
        return None;
    }

    if is_lingui_macro_specifier(spec) {
        warn_lingui_macro_shim_once();
        return Some("/@oj/lingui-macro-shim.js".to_string());
    }

    if let Some((base, query)) = spec.split_once('?') {
        if PASSTHROUGH_QUERIES.contains(&query) {
            let resolved = rewrite_specifier(
                root, public_dir, from, resolver, fs_allow, dir_cache, base, false,
            )
            .or_else(|| {
                resolve_in(resolver, dir, importer, base).ok().map(|p| {
                    allow_package(fs_allow, &p);
                    url_of(root, &p)
                })
            })?;
            return Some(format!("{resolved}?{query}"));
        }
    }

    // A package.json `browser` object can remap a dependency's own relative files
    // (or map one to `false`), and only the resolver applies that map: the
    // on-disk fast path is for app source.
    if (spec.starts_with("./") || spec.starts_with("../")) && !in_node_modules(dir) {
        if let Some(p) = find_relative_on_disk(dir, dir_cache, spec) {
            return Some(mark_css_import(
                root,
                url_of(root, &p),
                &p,
                css_import_marker,
            ));
        }
    }

    match resolve_in(resolver, dir, importer, spec) {
        // An alias (`@/assets/logo.svg`) or root-absolute import of a style
        // or asset gets the same `?import` / `?url` marks a relative one does.
        Ok(resolved) if !in_node_modules(&resolved) && resolved.starts_with(root) => Some(
            mark_css_import(root, url_of(root, &resolved), &resolved, css_import_marker),
        ),
        Ok(resolved) => {
            allow_package(fs_allow, &resolved);
            let url = url_of(root, &resolved);
            // An asset in a package, or outside the root (`/@fs`), takes the
            // `?url` mark an asset under the root takes: Vite's import
            // analysis marks every import that is neither JS nor CSS
            // `?import` wherever it resolved, so the module url is never
            // the bare url the file is fetched at.
            Some(if css_import_marker && is_asset_path(root, &resolved) {
                format!("{url}?url")
            } else {
                url
            })
        }
        Err(err) if err.ignored => {
            // The package's `browser` field maps this specifier to false: serve an
            // empty module like Vite so the importing dep still loads.
            Some("/@oj-empty".to_string())
        }
        Err(err) => {
            // A missing OPTIONAL peer resolves to a stub that errors when evaluated,
            // naming both sides (Vite's optionalPeerDepId), not a link-time failure.
            if let Some(url) = optional_peer_dep_url(root, dir, spec) {
                return Some(url);
            }
            // virtual:/\0 ids are expected to miss the disk resolver (the plugin
            // fallback serves them), so a "cannot resolve" line is noise.
            let plugin_virtual = spec.starts_with("virtual:") || spec.starts_with('\0');
            if !(spec.starts_with("./")
                || spec.starts_with("../")
                || plugin_virtual
                || is_node_builtin(spec))
            {
                eprintln!("oj: cannot resolve '{spec}': {err}");
                oj_diag::emit(
                    oj_diag::Event::new(
                        oj_diag::Kind::ResolveError,
                        format!("cannot resolve '{spec}': {err}"),
                    )
                    .warn(),
                );
            }
            None
        }
    }
}

// A root-relative URL is already servable, but a plugin can emit an absolute fs
// path under root: rewrite it to its URL, preserving the query (Vite parity).
fn rewrite_absolute(
    root: &Path,
    fs_allow: &Mutex<std::collections::HashSet<PathBuf>>,
    dir_cache: &Mutex<DirCache>,
    spec: &str,
) -> Option<String> {
    let (base, query) = match spec.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (spec, None),
    };
    let p = Path::new(base);
    if !is_file_cached(dir_cache, p) {
        return None;
    }
    let url = if p.starts_with(root) {
        url_of(root, p)
    } else {
        // An absolute path OUTSIDE root: serve through /@fs (Vite's
        // FS_PREFIX) and allow its package for the fs guard.
        allow_package(fs_allow, p);
        url_of(root, p)
    };
    Some(match query {
        Some(q) => format!("{url}?{q}"),
        None => url,
    })
}

/// A root-relative import of an asset under the public dir (`/assets/logo.png`
/// for `public/assets/logo.png`), marked `?url` so the browser asks for its
/// url module, as a relative asset import is marked by [`mark_css_import`].
/// Vite's resolver finds nothing under the root for such a specifier and
/// vite:asset's resolveId answers with the url as written (checkPublicFile);
/// importAnalysis then marks it `?import` (isExplicitImportRequired), the
/// mark its servePublicMiddleware steps aside for, so the asset plugin's
/// load serves `export default "/assets/logo.png"` (fileToDevUrl) where the
/// bare url is the file's bytes. One that already carries a query (`?url`,
/// `?raw`, `?inline`) is left as written: the server reads that query. The
/// exception is `?no-inline`, the one query the exported url keeps, which
/// is returned as written for [`mark_no_inline_import`] to mark `&import`.
/// A public file that is not an asset never gets here: the import is
/// refused first (see [`public_non_asset_import`]).
fn mark_public_asset_import(
    root: &Path,
    public_dir: Option<&Path>,
    dir_cache: &Mutex<DirCache>,
    spec: &str,
) -> Option<String> {
    let public = public_dir?;
    let (clean, query) = spec
        .split_once('?')
        .map_or((spec, None), |(clean, query)| (clean, Some(query)));
    let mark = match query {
        None => "?url",
        Some(_) if explicit_asset_kind(query).is_none() && query_asset_kind(query).is_some() => "",
        Some(_) => return None,
    };
    let rel = clean.strip_prefix('/')?;
    if rel.starts_with('/') || clean.contains('#') {
        return None;
    }
    let file = normalize(&public.join(rel));
    (file.starts_with(public) && is_file_cached(dir_cache, &file) && is_asset_path(root, &file))
        .then(|| format!("{spec}{mark}"))
}

/// Vite's urlRE (`(\?|&)url(?:&|$)`): the import asks for the file's url.
fn asks_for_url(spec: &str) -> bool {
    spec.split_once('?')
        .is_some_and(|(_, query)| query.split('&').any(|param| param == "url"))
}

/// Whether `spec` imports a file under the public dir that is not an asset,
/// the import Vite's importAnalysis refuses before it resolves anything:
/// `specifier[0] === '/'`, not `config.assetsInclude(cleanUrl(specifier))`,
/// no `?url`, and `checkPublicFile(specifier, config)`. A script, a
/// stylesheet or a JSON file in `public/` is copied as it is by the build
/// and has no module to import; only its url can be asked for.
pub(crate) fn public_non_asset_import(
    root: &Path,
    public_dir: Option<&Path>,
    dir_cache: &Mutex<DirCache>,
    spec: &str,
) -> bool {
    let (Some(public), Some(rel)) = (public_dir, spec.strip_prefix('/')) else {
        return false;
    };
    if rel.starts_with('/') || asks_for_url(spec) {
        return false;
    }
    let clean = rel.split(['?', '#']).next().unwrap_or(rel);
    let file = normalize(&public.join(clean));
    file.starts_with(public) && is_file_cached(dir_cache, &file) && !is_asset_path(root, &file)
}

pub(crate) const PUBLIC_NON_ASSET_MARK: &str = "Cannot import non-asset file ";

/// Vite's error for [`public_non_asset_import`], word for word, in oj's
/// `title\nfile:line:col message\nframe` shape.
pub(crate) fn public_non_asset_import_error(
    root: &Path,
    file: &Path,
    source: &str,
    spec: &str,
) -> String {
    let (rel, line, col, frame) = import_site(root, file, source, spec);
    // Vite's injectQuery(specifier, 'url').
    let with_url = if spec.contains('?') {
        format!("{spec}&url")
    } else {
        format!("{spec}?url")
    };
    format!(
        "compile error:\n{rel}:{line}:{col} {PUBLIC_NON_ASSET_MARK}{spec} which is inside /public. \
         JS/CSS files inside /public are copied as-is on build and can only be referenced via \
         <script src> or <link href> in html. If you want to get the URL of that file, use \
         {with_url} instead.\n{line:>4} | {frame}\n"
    )
}

/// Where `spec` is quoted in `source`: the importer's path under the root,
/// the line and column of the specifier, and that line.
fn import_site<'a>(
    root: &Path,
    file: &Path,
    source: &'a str,
    spec: &str,
) -> (String, usize, usize, &'a str) {
    let rel = file
        .strip_prefix(root)
        .unwrap_or(file)
        .display()
        .to_string();
    let quoted = ['"', '\'', '`']
        .iter()
        .find_map(|q| source.find(&format!("{q}{spec}{q}")).map(|p| p + 1));
    let (line, col) = match quoted {
        Some(pos) => {
            let before = &source[..pos];
            let line = before.matches('\n').count() + 1;
            let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            (line, col)
        }
        None => (1, 1),
    };
    (rel, line, col, source.lines().nth(line - 1).unwrap_or(""))
}

/// The file a relative import names, trying `.ts`/`.tsx` for a missing `.js`/`.jsx`
/// and the compilable extensions for an extensionless path.
fn find_relative_on_disk(dir: &Path, dir_cache: &Mutex<DirCache>, spec: &str) -> Option<PathBuf> {
    let mut joined = normalize(&dir.join(spec));
    if !is_file_cached(dir_cache, &joined) {
        if let Some("js" | "jsx") = joined.extension().and_then(|e| e.to_str()) {
            if let Some(alt) = ["ts", "tsx"]
                .iter()
                .map(|ext| joined.with_extension(ext))
                .find(|alt| is_file_cached(dir_cache, alt))
            {
                joined = alt;
            }
        }
    }
    if is_file_cached(dir_cache, &joined) {
        Some(joined)
    } else if joined.extension().is_none() {
        COMPILABLE
            .iter()
            .map(|ext| joined.with_extension(ext))
            .find(|c| is_file_cached(dir_cache, c))
    } else {
        None
    }
}

/// Marks a style import `?import` and an asset import `?url`, when requested.
fn mark_css_import(root: &Path, url: String, file: &Path, css_import_marker: bool) -> String {
    if css_import_marker && is_style_url(&url) {
        format!("{url}?import")
    } else if css_import_marker && is_asset_path(root, file) {
        format!("{url}?url")
    } else {
        url
    }
}

/// Lets the fs guard serve files from the package containing `file`.
fn allow_package(fs_allow: &Mutex<std::collections::HashSet<PathBuf>>, file: &Path) {
    allow_root(fs_allow, package_root(file));
}

pub(crate) fn in_node_modules(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "node_modules")
}

/// The (canonical) workspace root for an app root, cached: `url_of` runs per
/// rewritten import and must not walk ancestors every time.
pub(crate) fn workspace_of(root: &Path) -> PathBuf {
    static CACHE: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, PathBuf>>> =
        std::sync::Mutex::new(None);
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(std::collections::HashMap::new);
    if let Some(ws) = map.get(root) {
        return ws.clone();
    }
    let ws = oj_cache::store::workspace_root(root);
    let ws = std::fs::canonicalize(&ws).unwrap_or(ws);
    map.insert(root.to_path_buf(), ws.clone());
    ws
}

pub(crate) fn url_of(root: &Path, file: &Path) -> String {
    if let Ok(rel) = file.strip_prefix(root) {
        return format!("/{}", rel.display());
    }
    // In-workspace files outside the root (hoisted node_modules, monorepo
    // siblings) get the worktree-independent form: the serving worktree
    // expands `@mono/` against its OWN workspace root, so cached artifacts
    // carrying these URLs mean the same thing in every worktree.
    let workspace = workspace_of(root);
    if let Ok(rel) = file.strip_prefix(&workspace) {
        return format!("/@fs/@mono/{}", rel.display());
    }
    if let Ok(canon) = std::fs::canonicalize(file) {
        if let Ok(rel) = canon.strip_prefix(&workspace) {
            return format!("/@fs/@mono/{}", rel.display());
        }
    }
    format!("/@fs{}", file.display())
}

/// The reverse of `url_of` for `/@fs` request paths: the piece after `/@fs`,
/// with `/@mono/<rel>` expanded against this server's workspace root.
pub(crate) fn fs_url_to_path(workspace: &Path, after_fs: &str) -> PathBuf {
    match after_fs.strip_prefix("/@mono/") {
        Some(rel) => workspace.join(rel),
        None => PathBuf::from(after_fs),
    }
}

/// Encode an importer for an `/@id/...?importer=` URL. In-root importers
/// encode root-relative (`ws:<rel>`), in-workspace ones workspace-relative
/// (`mono:<rel>`), so rewritten imports in cached artifacts are
/// worktree-independent; the decode side re-roots against the SERVING
/// worktree. Anything else (virtual ids, external paths) encodes verbatim.
pub(crate) fn encode_importer(root: &Path, importer: &str) -> String {
    if let Some(rel) = oj_cache::store::rel_key(root, Path::new(importer)) {
        return hex_encode(&format!("ws:{rel}"));
    }
    let workspace = workspace_of(root);
    if let Some(rel) = oj_cache::store::rel_key(&workspace, Path::new(importer)) {
        return hex_encode(&format!("mono:{rel}"));
    }
    // The workspace is canonical; an importer in a different spelling
    // (/var vs /private/var) still relativizes through its realpath.
    if let Ok(canon) = std::fs::canonicalize(importer) {
        if let Some(rel) = oj_cache::store::rel_key(&workspace, &canon) {
            return hex_encode(&format!("mono:{rel}"));
        }
    }
    hex_encode(importer)
}

/// The inverse of `encode_importer`, against this server's root/workspace.
pub(crate) fn decode_importer(root: &Path, decoded: &str) -> String {
    if let Some(rel) = decoded.strip_prefix("ws:") {
        return root.join(rel).to_string_lossy().into_owned();
    }
    if let Some(rel) = decoded.strip_prefix("mono:") {
        return workspace_of(root).join(rel).to_string_lossy().into_owned();
    }
    decoded.to_string()
}

/// The URL component of a module-cache key: `/@fs/<abs>` URLs under the
/// workspace key by their relative spelling, so a hoisted dep's path-free
/// entry is one entry for every worktree. Serving is untouched.
pub(crate) fn key_url(workspace: &Path, url: &str) -> String {
    let Some(rest) = url.strip_prefix("/@fs/") else {
        return url.to_string();
    };
    let (path_part, query) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let abs = PathBuf::from(format!("/{}", path_part.trim_start_matches('/')));
    match oj_cache::store::rel_key(workspace, &abs) {
        Some(rel) => match query {
            Some(q) => format!("/@fs/@mono/{rel}?{q}"),
            None => format!("/@fs/@mono/{rel}"),
        },
        None => url.to_string(),
    }
}

/// The inverse of [`url_of`]: the file a served url names, its query and
/// fragment dropped. Not a request-url resolution (no public dir, no
/// decoding): for the urls oj itself made with `url_of`.
pub(crate) fn file_of_url(root: &Path, url: &str) -> PathBuf {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    match path.strip_prefix("/@fs/") {
        Some(abs) => PathBuf::from(format!("/{abs}")),
        None => root.join(path.trim_start_matches('/')),
    }
}

/// A `./` or `../` import that neither exists nor resolves. The query is dropped
/// first: an unknown query on an existing file is not a missing module.
pub(crate) fn relative_import_missing(dir: &Path, resolver: &OjResolver, spec: &str) -> bool {
    if !(spec.starts_with("./") || spec.starts_with("../")) {
        return false;
    }
    let base = spec.split('?').next().unwrap_or(spec);
    !normalize(&dir.join(base)).is_file() && resolver.resolve(dir, base).is_err_and(|e| !e.ignored)
}

/// A bare import the resolver cannot find and nothing else answers (builtin,
/// virtual id, data:, browser-false mapping): Vite's importAnalysis fails these.
#[cfg(test)]
pub(crate) fn bare_import_unresolved(dir: &Path, resolver: &OjResolver, spec: &str) -> bool {
    bare_import_unresolved_in(Importer::dir(dir), resolver, spec)
}

/// [`bare_import_unresolved`] from the importing file when it is known, so
/// tsconfig `paths` decide as they do for the import's own rewrite.
pub(crate) fn bare_import_unresolved_in(
    from: Importer<'_>,
    resolver: &OjResolver,
    spec: &str,
) -> bool {
    if !is_bare_specifier(spec)
        || spec.is_empty()
        || spec.starts_with("virtual:")
        || spec.starts_with('\0')
        || spec.starts_with("data:")
        || is_node_builtin(spec)
        || is_lingui_macro_specifier(spec)
    {
        return false;
    }
    let base = spec.split('?').next().unwrap_or(spec);
    resolve_in(resolver, from.dir, from.file, base).is_err_and(|e| !e.ignored)
}

pub(crate) const UNRESOLVED_IMPORT_MARK: &str = "Failed to resolve import \"";

pub(crate) fn is_unresolved_import_error(err: &str) -> bool {
    err.contains(UNRESOLVED_IMPORT_MARK)
}

/// Vite's missing-import error in oj's `title\nfile:line:col message\nframe` shape;
/// the position is where the specifier is quoted in the (plugin-transformed) source.
pub(crate) fn unresolved_import_error(
    root: &Path,
    file: &Path,
    source: &str,
    spec: &str,
) -> String {
    let (rel, line, col, frame) = import_site(root, file, source, spec);
    format!(
        "compile error:\n{rel}:{line}:{col} {UNRESOLVED_IMPORT_MARK}{spec}\" from \"{rel}\". Does the file exist?\n{line:>4} | {frame}\n"
    )
}

pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn locate(root: &Path, public_dir: Option<&Path>, rel: &str) -> Option<PathBuf> {
    if rel.split('/').any(|seg| seg == "..") {
        return None;
    }
    let base = root.join(rel);
    if base.is_file() {
        return Some(base);
    }
    if base.extension().is_none() {
        for ext in COMPILABLE {
            let candidate = base.with_extension(ext);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let public = public_dir?.join(rel);
    if public.is_file() {
        return Some(public);
    }
    None
}

/// `spec` from the importing file when it is known (tsconfig `paths` check
/// it as Vite does), else from its directory.
pub(crate) fn resolve_in(
    resolver: &OjResolver,
    dir: &Path,
    importer: Option<&Path>,
    spec: &str,
) -> Result<PathBuf, oj_resolver::ResolveFailure> {
    match importer {
        Some(file) => resolver.resolve_from(file, spec),
        None => resolver.resolve(dir, spec),
    }
}
