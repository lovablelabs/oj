// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The one list of file types oj treats as static assets (a module import
//! yields the file's URL), shared by the dev server and the production build so
//! the two never diverge. Mirrors Vite's `KNOWN_ASSET_TYPES`; matching is
//! case-insensitive like Vite's `DEFAULT_ASSETS_RE` (`/i`), so a camera's
//! `photo.JPG` is an asset too.

pub const KNOWN_ASSET_TYPES: &[&str] = &[
    // images
    "apng",
    "bmp",
    "png",
    "jpg",
    "jpeg",
    "jfif",
    "pjpeg",
    "pjp",
    "gif",
    "svg",
    "ico",
    "webp",
    "avif",
    "cur",
    "jxl",
    // media
    "mp4",
    "webm",
    "ogg",
    "mp3",
    "wav",
    "flac",
    "aac",
    "opus",
    "mov",
    "m4a",
    "vtt",
    // fonts
    "woff",
    "woff2",
    "eot",
    "ttf",
    "otf",
    // other
    "webmanifest",
    "pdf",
    "txt",
];

/// Whether a file extension (no dot) names a known asset type, ignoring case.
pub fn is_asset_ext(ext: &str) -> bool {
    KNOWN_ASSET_TYPES
        .iter()
        .any(|k| k.eq_ignore_ascii_case(ext))
}

/// The extension of a url or path with any `?query` / `#hash` removed, e.g.
/// `"/src/a.PNG?url"` -> `Some("PNG")`.
pub fn clean_ext(url: &str) -> Option<&str> {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    let name = clean.rsplit(['/', '\\']).next().unwrap_or(clean);
    let (_, ext) = name.rsplit_once('.')?;
    (!ext.is_empty()).then_some(ext)
}

/// Whether a url or path (query and hash ignored) names a known asset type.
pub fn is_asset_url(url: &str) -> bool {
    clean_ext(url).is_some_and(is_asset_ext)
}

/// Vite's `assetsInclude`, resolved: the files beyond the known types whose
/// import is their URL (`config.assetsInclude(file)` in Vite: the
/// `DEFAULT_ASSETS_RE` test or `createFilter(config.assetsInclude)`).
/// Patterns are read as that `createFilter` (@rollup/pluginutils, called
/// with no `resolve` option) reads them:
///
/// - a glob that starts with `**` or is absolute is used as written, so
///   `**/*.gltf` names a `.gltf` anywhere, in the app or outside it;
/// - any other glob is resolved against the directory the process was
///   started from (`resolve("")`), not the app root;
/// - a RegExp is tested against the whole path;
/// - picomatch runs with `dot: true`, and an id holding a NUL names nothing.
///
/// Installed from the resolved config ([`install_assets_include`]), one
/// filter per app root, as each Vite server consults its own resolved
/// config: a lookup names the app it is for, so a process that loads
/// several apps (the dev server's tests boot many servers side by side)
/// never judges one app's file by another's patterns.
struct AssetsInclude {
    /// The root as it was given and as it resolves, so either spelling of
    /// one app finds its filter.
    roots: Vec<std::path::PathBuf>,
    globs: globset::GlobSet,
    regexes: Vec<regex::Regex>,
}

impl AssetsInclude {
    fn matches(&self, path: &str) -> bool {
        self.globs.is_match(path) || self.regexes.iter().any(|re| re.is_match(path))
    }

    /// By the bytes of the path first: this runs for every import a server
    /// rewrites, and a root is nearly always handed over as it was stored.
    fn is_for(&self, root: &std::path::Path) -> bool {
        self.roots
            .iter()
            .any(|r| r.as_os_str() == root.as_os_str() || r == root)
    }

    /// `path` (absolute or a served url's, `/`-separated) under any spelling
    /// of the root: as it is, moved from the spelling it is under to the
    /// others (a glob resolved against the start directory names the root
    /// as the system spells it, a path may name it through a symlink), and,
    /// for a path under none that is no file elsewhere, joined under each.
    fn matches_under_the_root(&self, path: &str) -> bool {
        if self.matches(path) {
            return true;
        }
        let as_path = std::path::Path::new(path);
        let slashed = |p: std::path::PathBuf| p.to_string_lossy().replace('\\', "/");
        let mut under_a_root = false;
        for root in &self.roots {
            let Ok(rest) = as_path.strip_prefix(root) else {
                continue;
            };
            under_a_root = true;
            for other in self.roots.iter().filter(|other| *other != root) {
                if self.matches(&slashed(other.join(rest))) {
                    return true;
                }
            }
        }
        if under_a_root || as_path.exists() {
            return false;
        }
        let rest = path.trim_start_matches('/');
        self.roots
            .iter()
            .any(|root| self.matches(&slashed(root.join(rest))))
    }
}

/// A relative glob against its base, as `posix.join(base, glob)` in
/// getMatcherString: `.` segments dropped and each `..` taking the segment
/// before it, so `../shared/*.obj` names the base's sibling. The base's own
/// characters are literal (pluginutils escapes them for picomatch).
fn resolved_glob(base: &str, glob: &str) -> String {
    let mut segments: Vec<String> = base
        .split('/')
        .filter(|s| !s.is_empty())
        .map(globset::escape)
        .collect();
    for segment in glob.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other.to_string()),
        }
    }
    let joined = segments.join("/");
    if base.starts_with('/') {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Each root's filter, the last installed for it.
static ASSETS_INCLUDE: std::sync::RwLock<Vec<AssetsInclude>> = std::sync::RwLock::new(Vec::new());

/// Installs `root`'s `assetsInclude` for [`is_included_asset`]: string
/// globs and `{ "regex": source, "flags": flags }` objects, as the config
/// extraction carries them. `base` is the directory relative globs resolve
/// against: the one the process was started from, as Vite's. An empty list
/// names nothing for `root`; every other root's filter stays as it is. A
/// pattern that does not parse is skipped, as picomatch would never have
/// matched it.
pub fn install_assets_include(
    patterns: &[serde_json::Value],
    root: &std::path::Path,
    base: &std::path::Path,
) {
    let mut globs = globset::GlobSetBuilder::new();
    let mut regexes = Vec::new();
    let base_slash = base.to_string_lossy().replace('\\', "/");
    for p in patterns {
        match p {
            serde_json::Value::String(glob) => {
                // getMatcherString: `**...` and absolute patterns stand as
                // written, the rest join the resolution base.
                let pattern = if glob.starts_with("**") || std::path::Path::new(glob).is_absolute()
                {
                    glob.replace('\\', "/")
                } else {
                    resolved_glob(&base_slash, &glob.replace('\\', "/"))
                };
                // picomatch: `*` stops at `/`, `**` crosses directories,
                // and createFilter matches dotfiles (`dot: true`).
                if let Ok(g) = globset::GlobBuilder::new(&pattern)
                    .literal_separator(true)
                    .build()
                {
                    globs.add(g);
                }
            }
            serde_json::Value::Object(o) => {
                let Some(source) = o.get("regex").and_then(|v| v.as_str()) else {
                    continue;
                };
                let flags = o.get("flags").and_then(|v| v.as_str()).unwrap_or("");
                if let Ok(re) = regex::RegexBuilder::new(source)
                    .case_insensitive(flags.contains('i'))
                    .multi_line(flags.contains('m'))
                    .dot_matches_new_line(flags.contains('s'))
                    .build()
                {
                    regexes.push(re);
                }
            }
            _ => {}
        }
    }
    let mut roots = vec![root.to_path_buf()];
    if let Ok(real) = std::fs::canonicalize(root) {
        if real != root {
            roots.push(real);
        }
    }
    let installed = AssetsInclude {
        roots,
        globs: globs.build().unwrap_or_else(|_| globset::GlobSet::empty()),
        regexes,
    };
    let mut filters = ASSETS_INCLUDE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Either spelling of the root replaces the filter it had.
    filters.retain(|f| !installed.roots.iter().any(|r| f.is_for(r)));
    filters.push(installed);
}

/// Whether the `assetsInclude` of the app at `root` names this file (query
/// and hash ignored): Vite's `config.assetsInclude(cleanUrl(id))` beyond
/// the known types. The path is judged as it is, as Vite judges the id it
/// is handed; a served url's root-relative path (`/src/x.gltf`, no file at
/// the filesystem root) is tried under the root too, where a glob resolved
/// against a directory finds it. An app that installed no filter (no
/// config, or one without `assetsInclude`) names nothing.
pub fn is_included_asset(root: &std::path::Path, path: &str) -> bool {
    let filters = ASSETS_INCLUDE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(filter) = filters.iter().find(|f| f.is_for(root)) else {
        return false;
    };
    if filter.globs.is_empty() && filter.regexes.is_empty() {
        return false;
    }
    let clean = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .replace('\\', "/");
    if clean.is_empty() || clean.contains('\0') {
        return false;
    }
    filter.matches_under_the_root(&clean)
}

/// Whether a path or url is an asset of the app at `root`: a known type by
/// its extension, or a file its config's `assetsInclude` names.
pub fn is_asset_path(root: &std::path::Path, path: &str) -> bool {
    is_asset_url(path) || is_included_asset(root, path)
}

/// MIME type for an asset extension (case-insensitive), used for `data:` URLs
/// and for serving, as Vite's asset plugin looks it up (`assetToDataURL`:
/// `mrmime.lookup(file) ?? "application/octet-stream"`). Unknown types are
/// `application/octet-stream`.
pub fn asset_mime(ext: &str) -> &'static str {
    let ext = ext.trim().to_ascii_lowercase();
    MIMES
        .binary_search_by(|(known, _)| known.cmp(&ext.as_str()))
        .map_or("application/octet-stream", |at| MIMES[at].1)
}

/// mrmime 2.0.1's table (`mimes`, 438 entries), as Vite 8.4 vendors it,
/// with the four types its asset plugin registers over it
/// (`registerCustomMime`: `ico` and `cur` as `image/x-icon`, `flac` as
/// `audio/flac`, `eot` as `application/vnd.ms-fontobject`), sorted by
/// extension for the binary search. mrmime knows no `jfif`, `pjpeg` or
/// `pjp`: those fall to the octet stream, as they do in Vite.
const MIMES: &[(&str, &str)] = &[
    ("3g2", "video/3gpp2"),
    ("3gp", "video/3gpp"),
    ("3gpp", "video/3gpp"),
    ("3mf", "model/3mf"),
    ("aac", "audio/aac"),
    ("ac", "application/pkix-attr-cert"),
    ("adp", "audio/adpcm"),
    ("adts", "audio/aac"),
    ("ai", "application/postscript"),
    ("aml", "application/automationml-aml+xml"),
    ("amlx", "application/automationml-amlx+zip"),
    ("amr", "audio/amr"),
    ("apng", "image/apng"),
    ("appcache", "text/cache-manifest"),
    ("appinstaller", "application/appinstaller"),
    ("appx", "application/appx"),
    ("appxbundle", "application/appxbundle"),
    ("asc", "application/pgp-keys"),
    ("atom", "application/atom+xml"),
    ("atomcat", "application/atomcat+xml"),
    ("atomdeleted", "application/atomdeleted+xml"),
    ("atomsvc", "application/atomsvc+xml"),
    ("au", "audio/basic"),
    ("avci", "image/avci"),
    ("avcs", "image/avcs"),
    ("avif", "image/avif"),
    ("aw", "application/applixware"),
    ("bdoc", "application/bdoc"),
    ("bin", "application/octet-stream"),
    ("bmp", "image/bmp"),
    ("bpk", "application/octet-stream"),
    ("btf", "image/prs.btif"),
    ("btif", "image/prs.btif"),
    ("buffer", "application/octet-stream"),
    ("ccxml", "application/ccxml+xml"),
    ("cdfx", "application/cdfx+xml"),
    ("cdmia", "application/cdmi-capability"),
    ("cdmic", "application/cdmi-container"),
    ("cdmid", "application/cdmi-domain"),
    ("cdmio", "application/cdmi-object"),
    ("cdmiq", "application/cdmi-queue"),
    ("cer", "application/pkix-cert"),
    ("cgm", "image/cgm"),
    ("cjs", "application/node"),
    ("class", "application/java-vm"),
    ("coffee", "text/coffeescript"),
    ("conf", "text/plain"),
    ("cpl", "application/cpl+xml"),
    ("cpt", "application/mac-compactpro"),
    ("crl", "application/pkix-crl"),
    ("css", "text/css"),
    ("csv", "text/csv"),
    ("cu", "application/cu-seeme"),
    ("cur", "image/x-icon"),
    ("cwl", "application/cwl"),
    ("cww", "application/prs.cww"),
    ("davmount", "application/davmount+xml"),
    ("dbk", "application/docbook+xml"),
    ("deb", "application/octet-stream"),
    ("def", "text/plain"),
    ("deploy", "application/octet-stream"),
    ("dib", "image/bmp"),
    (
        "disposition-notification",
        "message/disposition-notification",
    ),
    ("dist", "application/octet-stream"),
    ("distz", "application/octet-stream"),
    ("dll", "application/octet-stream"),
    ("dmg", "application/octet-stream"),
    ("dms", "application/octet-stream"),
    ("doc", "application/msword"),
    ("dot", "application/msword"),
    ("dpx", "image/dpx"),
    ("drle", "image/dicom-rle"),
    ("dsc", "text/prs.lines.tag"),
    ("dssc", "application/dssc+der"),
    ("dtd", "application/xml-dtd"),
    ("dump", "application/octet-stream"),
    ("dwd", "application/atsc-dwd+xml"),
    ("ear", "application/java-archive"),
    ("ecma", "application/ecmascript"),
    ("elc", "application/octet-stream"),
    ("emf", "image/emf"),
    ("eml", "message/rfc822"),
    ("emma", "application/emma+xml"),
    ("emotionml", "application/emotionml+xml"),
    ("eot", "application/vnd.ms-fontobject"),
    ("eps", "application/postscript"),
    ("epub", "application/epub+zip"),
    ("exe", "application/octet-stream"),
    ("exi", "application/exi"),
    ("exp", "application/express"),
    ("exr", "image/aces"),
    ("ez", "application/andrew-inset"),
    ("fdf", "application/fdf"),
    ("fdt", "application/fdt+xml"),
    ("fits", "image/fits"),
    ("flac", "audio/flac"),
    ("g3", "image/g3fax"),
    ("gbr", "application/rpki-ghostbusters"),
    ("geojson", "application/geo+json"),
    ("gif", "image/gif"),
    ("glb", "model/gltf-binary"),
    ("gltf", "model/gltf+json"),
    ("gml", "application/gml+xml"),
    ("gpx", "application/gpx+xml"),
    ("gram", "application/srgs"),
    ("grxml", "application/srgs+xml"),
    ("gxf", "application/gxf"),
    ("gz", "application/gzip"),
    ("h261", "video/h261"),
    ("h263", "video/h263"),
    ("h264", "video/h264"),
    ("heic", "image/heic"),
    ("heics", "image/heic-sequence"),
    ("heif", "image/heif"),
    ("heifs", "image/heif-sequence"),
    ("hej2", "image/hej2k"),
    ("held", "application/atsc-held+xml"),
    ("hjson", "application/hjson"),
    ("hlp", "application/winhlp"),
    ("hqx", "application/mac-binhex40"),
    ("hsj2", "image/hsj2"),
    ("htm", "text/html"),
    ("html", "text/html"),
    ("ico", "image/x-icon"),
    ("ics", "text/calendar"),
    ("ief", "image/ief"),
    ("ifb", "text/calendar"),
    ("iges", "model/iges"),
    ("igs", "model/iges"),
    ("img", "application/octet-stream"),
    ("in", "text/plain"),
    ("ini", "text/plain"),
    ("ink", "application/inkml+xml"),
    ("inkml", "application/inkml+xml"),
    ("ipfix", "application/ipfix"),
    ("iso", "application/octet-stream"),
    ("its", "application/its+xml"),
    ("jade", "text/jade"),
    ("jar", "application/java-archive"),
    ("jhc", "image/jphc"),
    ("jls", "image/jls"),
    ("jp2", "image/jp2"),
    ("jpe", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("jpf", "image/jpx"),
    ("jpg", "image/jpeg"),
    ("jpg2", "image/jp2"),
    ("jpgm", "image/jpm"),
    ("jpgv", "video/jpeg"),
    ("jph", "image/jph"),
    ("jpm", "image/jpm"),
    ("jpx", "image/jpx"),
    ("js", "text/javascript"),
    ("json", "application/json"),
    ("json5", "application/json5"),
    ("jsonld", "application/ld+json"),
    ("jsonml", "application/jsonml+json"),
    ("jsx", "text/jsx"),
    ("jt", "model/jt"),
    ("jxl", "image/jxl"),
    ("jxr", "image/jxr"),
    ("jxra", "image/jxra"),
    ("jxrs", "image/jxrs"),
    ("jxs", "image/jxs"),
    ("jxsc", "image/jxsc"),
    ("jxsi", "image/jxsi"),
    ("jxss", "image/jxss"),
    ("kar", "audio/midi"),
    ("ktx", "image/ktx"),
    ("ktx2", "image/ktx2"),
    ("less", "text/less"),
    ("lgr", "application/lgr+xml"),
    ("list", "text/plain"),
    ("litcoffee", "text/coffeescript"),
    ("log", "text/plain"),
    ("lostxml", "application/lost+xml"),
    ("lrf", "application/octet-stream"),
    ("m1v", "video/mpeg"),
    ("m21", "application/mp21"),
    ("m2a", "audio/mpeg"),
    ("m2t", "video/mp2t"),
    ("m2ts", "video/mp2t"),
    ("m2v", "video/mpeg"),
    ("m3a", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("m4p", "application/mp4"),
    ("m4s", "video/iso.segment"),
    ("ma", "application/mathematica"),
    ("mads", "application/mads+xml"),
    ("maei", "application/mmt-aei+xml"),
    ("man", "text/troff"),
    ("manifest", "text/cache-manifest"),
    ("map", "application/json"),
    ("mar", "application/octet-stream"),
    ("markdown", "text/markdown"),
    ("mathml", "application/mathml+xml"),
    ("mb", "application/mathematica"),
    ("mbox", "application/mbox"),
    ("md", "text/markdown"),
    ("mdx", "text/mdx"),
    ("me", "text/troff"),
    ("mesh", "model/mesh"),
    ("meta4", "application/metalink4+xml"),
    ("metalink", "application/metalink+xml"),
    ("mets", "application/mets+xml"),
    ("mft", "application/rpki-manifest"),
    ("mid", "audio/midi"),
    ("midi", "audio/midi"),
    ("mime", "message/rfc822"),
    ("mj2", "video/mj2"),
    ("mjp2", "video/mj2"),
    ("mjs", "text/javascript"),
    ("mml", "text/mathml"),
    ("mods", "application/mods+xml"),
    ("mov", "video/quicktime"),
    ("mp2", "audio/mpeg"),
    ("mp21", "application/mp21"),
    ("mp2a", "audio/mpeg"),
    ("mp3", "audio/mpeg"),
    ("mp4", "video/mp4"),
    ("mp4a", "audio/mp4"),
    ("mp4s", "application/mp4"),
    ("mp4v", "video/mp4"),
    ("mpd", "application/dash+xml"),
    ("mpe", "video/mpeg"),
    ("mpeg", "video/mpeg"),
    ("mpf", "application/media-policy-dataset+xml"),
    ("mpg", "video/mpeg"),
    ("mpg4", "video/mp4"),
    ("mpga", "audio/mpeg"),
    ("mpp", "application/dash-patch+xml"),
    ("mrc", "application/marc"),
    ("mrcx", "application/marcxml+xml"),
    ("ms", "text/troff"),
    ("mscml", "application/mediaservercontrol+xml"),
    ("msh", "model/mesh"),
    ("msi", "application/octet-stream"),
    ("msix", "application/msix"),
    ("msixbundle", "application/msixbundle"),
    ("msm", "application/octet-stream"),
    ("msp", "application/octet-stream"),
    ("mtl", "model/mtl"),
    ("mts", "video/mp2t"),
    ("musd", "application/mmt-usd+xml"),
    ("mxf", "application/mxf"),
    ("mxmf", "audio/mobile-xmf"),
    ("mxml", "application/xv+xml"),
    ("n3", "text/n3"),
    ("nb", "application/mathematica"),
    ("nq", "application/n-quads"),
    ("nt", "application/n-triples"),
    ("obj", "model/obj"),
    ("oda", "application/oda"),
    ("oga", "audio/ogg"),
    ("ogg", "audio/ogg"),
    ("ogv", "video/ogg"),
    ("ogx", "application/ogg"),
    ("omdoc", "application/omdoc+xml"),
    ("onepkg", "application/onenote"),
    ("onetmp", "application/onenote"),
    ("onetoc", "application/onenote"),
    ("onetoc2", "application/onenote"),
    ("opf", "application/oebps-package+xml"),
    ("opus", "audio/ogg"),
    ("otf", "font/otf"),
    ("owl", "application/rdf+xml"),
    ("oxps", "application/oxps"),
    ("p10", "application/pkcs10"),
    ("p7c", "application/pkcs7-mime"),
    ("p7m", "application/pkcs7-mime"),
    ("p7s", "application/pkcs7-signature"),
    ("p8", "application/pkcs8"),
    ("pdf", "application/pdf"),
    ("pfr", "application/font-tdpfr"),
    ("pgp", "application/pgp-encrypted"),
    ("pkg", "application/octet-stream"),
    ("pki", "application/pkixcmp"),
    ("pkipath", "application/pkix-pkipath"),
    ("pls", "application/pls+xml"),
    ("png", "image/png"),
    ("prc", "model/prc"),
    ("prf", "application/pics-rules"),
    ("provx", "application/provenance+xml"),
    ("ps", "application/postscript"),
    ("pskcxml", "application/pskc+xml"),
    ("pti", "image/prs.pti"),
    ("qt", "video/quicktime"),
    ("raml", "application/raml+yaml"),
    ("rapd", "application/route-apd+xml"),
    ("rdf", "application/rdf+xml"),
    ("relo", "application/p2p-overlay+xml"),
    ("rif", "application/reginfo+xml"),
    ("rl", "application/resource-lists+xml"),
    ("rld", "application/resource-lists-diff+xml"),
    ("rmi", "audio/midi"),
    ("rnc", "application/relax-ng-compact-syntax"),
    ("rng", "application/xml"),
    ("roa", "application/rpki-roa"),
    ("roff", "text/troff"),
    ("rq", "application/sparql-query"),
    ("rs", "application/rls-services+xml"),
    ("rsat", "application/atsc-rsat+xml"),
    ("rsd", "application/rsd+xml"),
    ("rsheet", "application/urc-ressheet+xml"),
    ("rss", "application/rss+xml"),
    ("rtf", "text/rtf"),
    ("rtx", "text/richtext"),
    ("rusd", "application/route-usd+xml"),
    ("s3m", "audio/s3m"),
    ("sbml", "application/sbml+xml"),
    ("scq", "application/scvp-cv-request"),
    ("scs", "application/scvp-cv-response"),
    ("sdp", "application/sdp"),
    ("senmlx", "application/senml+xml"),
    ("sensmlx", "application/sensml+xml"),
    ("ser", "application/java-serialized-object"),
    ("setpay", "application/set-payment-initiation"),
    ("setreg", "application/set-registration-initiation"),
    ("sgi", "image/sgi"),
    ("sgm", "text/sgml"),
    ("sgml", "text/sgml"),
    ("shex", "text/shex"),
    ("shf", "application/shf+xml"),
    ("shtml", "text/html"),
    ("sieve", "application/sieve"),
    ("sig", "application/pgp-signature"),
    ("sil", "audio/silk"),
    ("silo", "model/mesh"),
    ("siv", "application/sieve"),
    ("slim", "text/slim"),
    ("slm", "text/slim"),
    ("sls", "application/route-s-tsid+xml"),
    ("smi", "application/smil+xml"),
    ("smil", "application/smil+xml"),
    ("snd", "audio/basic"),
    ("so", "application/octet-stream"),
    ("spdx", "text/spdx"),
    ("spp", "application/scvp-vp-response"),
    ("spq", "application/scvp-vp-request"),
    ("spx", "audio/ogg"),
    ("sql", "application/sql"),
    ("sru", "application/sru+xml"),
    ("srx", "application/sparql-results+xml"),
    ("ssdl", "application/ssdl+xml"),
    ("ssml", "application/ssml+xml"),
    ("stk", "application/hyperstudio"),
    ("stl", "model/stl"),
    ("stpx", "model/step+xml"),
    ("stpxz", "model/step-xml+zip"),
    ("stpz", "model/step+zip"),
    ("styl", "text/stylus"),
    ("stylus", "text/stylus"),
    ("svg", "image/svg+xml"),
    ("svgz", "image/svg+xml"),
    ("swidtag", "application/swid+xml"),
    ("t", "text/troff"),
    ("t38", "image/t38"),
    ("td", "application/urc-targetdesc+xml"),
    ("tei", "application/tei+xml"),
    ("teicorpus", "application/tei+xml"),
    ("text", "text/plain"),
    ("tfi", "application/thraud+xml"),
    ("tfx", "image/tiff-fx"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("toml", "application/toml"),
    ("tr", "text/troff"),
    ("trig", "application/trig"),
    ("ts", "video/mp2t"),
    ("tsd", "application/timestamped-data"),
    ("tsv", "text/tab-separated-values"),
    ("ttc", "font/collection"),
    ("ttf", "font/ttf"),
    ("ttl", "text/turtle"),
    ("ttml", "application/ttml+xml"),
    ("txt", "text/plain"),
    ("u3d", "model/u3d"),
    ("u8dsn", "message/global-delivery-status"),
    ("u8hdr", "message/global-headers"),
    ("u8mdn", "message/global-disposition-notification"),
    ("u8msg", "message/global"),
    ("ubj", "application/ubjson"),
    ("uri", "text/uri-list"),
    ("uris", "text/uri-list"),
    ("urls", "text/uri-list"),
    ("vcard", "text/vcard"),
    ("vrml", "model/vrml"),
    ("vtt", "text/vtt"),
    ("vxml", "application/voicexml+xml"),
    ("war", "application/java-archive"),
    ("wasm", "application/wasm"),
    ("wav", "audio/wav"),
    ("weba", "audio/webm"),
    ("webm", "video/webm"),
    ("webmanifest", "application/manifest+json"),
    ("webp", "image/webp"),
    ("wgsl", "text/wgsl"),
    ("wgt", "application/widget"),
    ("wif", "application/watcherinfo+xml"),
    ("wmf", "image/wmf"),
    ("woff", "font/woff"),
    ("woff2", "font/woff2"),
    ("wrl", "model/vrml"),
    ("wsdl", "application/wsdl+xml"),
    ("wspolicy", "application/wspolicy+xml"),
    ("x3d", "model/x3d+xml"),
    ("x3db", "model/x3d+fastinfoset"),
    ("x3dbz", "model/x3d+binary"),
    ("x3dv", "model/x3d-vrml"),
    ("x3dvz", "model/x3d+vrml"),
    ("x3dz", "model/x3d+xml"),
    ("xaml", "application/xaml+xml"),
    ("xav", "application/xcap-att+xml"),
    ("xca", "application/xcap-caps+xml"),
    ("xcs", "application/calendar+xml"),
    ("xdf", "application/xcap-diff+xml"),
    ("xdssc", "application/dssc+xml"),
    ("xel", "application/xcap-el+xml"),
    ("xenc", "application/xenc+xml"),
    ("xer", "application/patch-ops-error+xml"),
    ("xfdf", "application/xfdf"),
    ("xht", "application/xhtml+xml"),
    ("xhtml", "application/xhtml+xml"),
    ("xhvml", "application/xv+xml"),
    ("xlf", "application/xliff+xml"),
    ("xm", "audio/xm"),
    ("xml", "text/xml"),
    ("xns", "application/xcap-ns+xml"),
    ("xop", "application/xop+xml"),
    ("xpl", "application/xproc+xml"),
    ("xsd", "application/xml"),
    ("xsf", "application/prs.xsf+xml"),
    ("xsl", "application/xml"),
    ("xslt", "application/xml"),
    ("xspf", "application/xspf+xml"),
    ("xvm", "application/xv+xml"),
    ("xvml", "application/xv+xml"),
    ("yaml", "text/yaml"),
    ("yang", "application/yang"),
    ("yin", "application/yin+xml"),
    ("yml", "text/yaml"),
    ("zip", "application/zip"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_vite_known_types_case_insensitively() {
        for ext in [
            "png",
            "PNG",
            "Jpg",
            "webmanifest",
            "pdf",
            "flac",
            "m4a",
            "aac",
            "opus",
            "vtt",
            "cur",
            "jxl",
            "txt",
        ] {
            assert!(is_asset_ext(ext), "{ext}");
        }
        for ext in ["ts", "tsx", "js", "css", "scss", "json", "html", "wasm", ""] {
            assert!(!is_asset_ext(ext), "{ext}");
        }
    }

    #[test]
    fn url_check_ignores_query_and_hash() {
        assert!(is_asset_url("/src/a.PNG?url"));
        assert!(is_asset_url("/img/x.svg#frag"));
        assert!(is_asset_url("C:\\\\app\\\\x.Woff2"));
        assert!(!is_asset_url("/src/a.png.tsx"));
        assert!(!is_asset_url("/src/noext"));
        assert!(!is_asset_url(""));
        assert_eq!(clean_ext("/a/b.min.JS?x"), Some("JS"));
    }

    // Vite's `assetsInclude` beyond the known types, pattern by pattern as
    // its `createFilter(config.assetsInclude)` answers (checked against
    // Vite 8's own createFilter): a `**` glob names a file anywhere, a
    // relative glob resolves against the directory the process started in,
    // a RegExp is tested against the whole path with its flags.
    #[test]
    fn configured_assets_include_names_more_files() {
        let dir = std::env::temp_dir().join(format!("oj-assets-include-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("app");
        let outside = dir.join("outside");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("x.gltf"), "x").unwrap();
        std::fs::write(outside.join("x.obj"), "x").unwrap();
        let under = |rel: &str| root.join(rel).to_string_lossy().replace('\\', "/");
        let included = |path: &str| is_included_asset(&root, path);
        // The process started in the app's root: Vite's usual run.
        install_assets_include(
            &[
                serde_json::json!("**/*.gltf"),
                serde_json::json!("./models/*.obj"),
                serde_json::json!("meshes/*.ply"),
                serde_json::json!({ "regex": "\\.BIN$", "flags": "i" }),
                serde_json::json!(7),
            ],
            &root,
            &root,
        );
        assert!(included(&under("src/scene.gltf")));
        assert!(included(&format!("{}?url", under("src/scene.gltf"))));
        assert!(included("/src/deep/scene.gltf"), "a served url's path");
        assert!(included(&under(".hidden/scene.gltf")), "dot: true");
        // createFilter("**/*.gltf")("/outside/x.gltf") is true: a `**`
        // pattern is not resolved against anything.
        assert!(
            included(&outside.join("x.gltf").to_string_lossy()),
            "a `**` glob names a file outside the root too, as in Vite"
        );
        assert!(included(&under("models/x.obj")), "a `./` pattern");
        assert!(included(&under("meshes/x.ply")), "a relative pattern");
        assert!(included("/models/x.obj"), "a served url under the root");
        assert!(!included(&under("src/models/x.obj")), "`*` stops at `/`");
        assert!(
            !included(&outside.join("x.obj").to_string_lossy()),
            "a resolved pattern names files under its base only"
        );
        assert!(included(&under("a/b.bin")), "the RegExp's `i` flag");
        assert!(
            included(&outside.join("c.BIN").to_string_lossy()),
            "a RegExp is tested against the whole path, anywhere"
        );
        assert!(!included(&under("src/scene.png")));
        assert!(!included("\0virtual:scene.gltf"));
        assert!(!included(&format!("{}\0x.gltf", under("src/"))), "a NUL");
        assert!(is_asset_path(&root, &under("src/scene.gltf")));
        assert!(is_asset_path(&root, &under("src/photo.PNG")));

        // Started elsewhere (`oj dev ./app` from the parent): a relative
        // glob resolves against that directory, a `**` one is unchanged.
        install_assets_include(
            &[
                serde_json::json!("**/*.gltf"),
                serde_json::json!("models/*.obj"),
            ],
            &root,
            &dir,
        );
        assert!(included(&under("src/scene.gltf")));
        assert!(
            !included(&under("models/x.obj")),
            "Vite resolves a relative pattern against the working directory"
        );
        assert!(included(&dir.join("models/x.obj").to_string_lossy()));

        // posix.join normalizes the pattern: `..` takes the segment before
        // it (createFilter("../shared/*.obj") names the base's sibling), `.`
        // and a doubled `/` are dropped.
        install_assets_include(
            &[
                serde_json::json!("../outside/*.obj"),
                serde_json::json!("./src/../models//*.ply"),
            ],
            &root,
            &root,
        );
        assert!(
            included(&outside.join("x.obj").to_string_lossy()),
            "`../outside/*.obj` names the root's sibling directory"
        );
        assert!(!included(&under("outside/x.obj")));
        assert!(included(&under("models/x.ply")));
        assert!(!included(&under("src/models/x.ply")));

        install_assets_include(&[], &root, &root);
        assert!(!included(&under("src/scene.gltf")), "uninstalled");
        assert!(is_asset_path(&root, &under("src/photo.PNG")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // One filter per root, and a lookup names its app: a process that loads
    // several apps' configs (the dev server's tests boot many servers in one
    // process) judges each app's files by its own config alone, as each Vite
    // server consults its own resolved config. A `**` glob and a RegExp match
    // anywhere, so nothing short of naming the app keeps one app's patterns
    // off another's files; an app that installed nothing names nothing.
    #[test]
    fn each_root_keeps_its_own_assets_include() {
        let dir =
            std::env::temp_dir().join(format!("oj-assets-include-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (first, second, third) = (dir.join("first"), dir.join("second"), dir.join("third"));
        for root in [&first, &second, &third] {
            std::fs::create_dir_all(root.join("src")).unwrap();
        }
        let at =
            |root: &std::path::Path, rel: &str| root.join(rel).to_string_lossy().replace('\\', "/");
        install_assets_include(
            &[
                serde_json::json!("**/*.splat"),
                serde_json::json!({ "regex": "\\.pointcloud$", "flags": "" }),
            ],
            &first,
            &first,
        );
        assert!(is_included_asset(&first, &at(&first, "src/a.splat")));

        // A second app whose config names nothing leaves the first's filter.
        install_assets_include(&[], &second, &second);
        assert!(
            is_included_asset(&first, &at(&first, "src/a.splat")),
            "another root's empty config cleared this root's filter"
        );
        assert!(is_included_asset(&first, "/src/a.splat"), "a served url");
        // Neither the second app nor one that never installed a filter (an
        // app with no vite.config) is judged by the first app's patterns:
        // not its files, not its served urls.
        for other in [&second, &third] {
            for path in [
                at(other, "src/a.pointcloud"),
                at(other, "src/a.splat"),
                "/src/a.pointcloud".to_string(),
                "/src/a.splat".to_string(),
            ] {
                assert!(
                    !is_included_asset(other, &path),
                    "the first app's patterns named {path} for another app"
                );
            }
        }
        // The first app's own patterns still reach a file anywhere, another
        // app's directory included: it is the asking app that matters.
        assert!(is_included_asset(&first, &at(&second, "src/a.splat")));

        // The second app names its own type: each root answers for itself.
        install_assets_include(&[serde_json::json!("**/*.voxels")], &second, &second);
        assert!(is_included_asset(&second, &at(&second, "src/a.voxels")));
        assert!(!is_included_asset(&first, &at(&first, "src/a.voxels")));
        assert!(!is_included_asset(&second, &at(&second, "src/a.splat")));

        // A root's own config replaces its filter, and only its own; the
        // root's other spelling (as it resolves) is the same app.
        let real = std::fs::canonicalize(&first).unwrap();
        assert!(is_included_asset(&real, &at(&real, "src/a.splat")));
        install_assets_include(&[], &real, &real);
        assert!(!is_included_asset(&first, &at(&first, "src/a.splat")));
        assert!(!is_included_asset(&real, &at(&real, "src/a.splat")));
        assert!(is_included_asset(&second, &at(&second, "src/a.voxels")));
        install_assets_include(&[], &second, &second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The root through a symlink and as it resolves are one app: a glob
    // resolved against the start directory (the system's spelling) names a
    // file or a served url asked for under the other spelling, as Vite,
    // whose ids are real paths, would.
    #[cfg(unix)]
    #[test]
    fn a_root_reached_through_a_symlink_is_the_same_app() {
        let dir =
            std::env::temp_dir().join(format!("oj-assets-include-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real/models")).unwrap();
        let real = std::fs::canonicalize(dir.join("real")).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let at = |root: &std::path::Path, rel: &str| root.join(rel).to_string_lossy().into_owned();

        // Installed under the symlink, started in the real directory.
        install_assets_include(&[serde_json::json!("models/*.obj")], &link, &real);
        for root in [&link, &real] {
            assert!(is_included_asset(root, &at(&real, "models/x.obj")));
            assert!(
                is_included_asset(root, &at(&link, "models/x.obj")),
                "a file named through the symlink"
            );
            assert!(is_included_asset(root, "/models/x.obj"), "a served url");
            assert!(!is_included_asset(root, &at(&link, "src/models/x.obj")));
        }
        install_assets_include(&[], &link, &real);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mime_is_case_insensitive_with_octet_stream_fallback() {
        assert_eq!(asset_mime("SVG"), "image/svg+xml");
        assert_eq!(asset_mime(" Png "), "image/png");
        assert_eq!(asset_mime("jfif"), "application/octet-stream");
        // mrmime 2.0.1 lacks these four; Vite's asset plugin adds them to
        // its table (asset.ts: `mrmime.mimes.ico = 'image/x-icon'` and the
        // rest), so a `?inline` favicon.ico is `data:image/x-icon;base64,…`
        // (Vite 8.4).
        assert_eq!(asset_mime("ico"), "image/x-icon");
        assert_eq!(asset_mime("cur"), "image/x-icon");
        assert_eq!(asset_mime("eot"), "application/vnd.ms-fontobject");
        assert_eq!(asset_mime("flac"), "audio/flac");
        assert_eq!(asset_mime("m4a"), "audio/mp4");
        assert_eq!(asset_mime("webmanifest"), "application/manifest+json");
        assert_eq!(asset_mime("xyz"), "application/octet-stream");
        assert_eq!(asset_mime(""), "application/octet-stream");
    }

    // A sample of mrmime 2.0.1's table, as Vite's `assetToDataURL` looks a
    // file's type up there (`mrmime.lookup(file) ?? "application/octet-stream"`),
    // and the table's order, which the lookup's binary search needs.
    #[test]
    fn the_mime_table_is_mrmimes() {
        for (ext, mime) in [
            ("glb", "model/gltf-binary"),
            ("gltf", "model/gltf+json"),
            ("ics", "text/calendar"),
            ("gz", "application/gzip"),
            ("ts", "video/mp2t"),
            ("ogv", "video/ogg"),
            ("heic", "image/heic"),
            ("ktx2", "image/ktx2"),
            ("stl", "model/stl"),
            ("ico", "image/x-icon"),
            ("js", "text/javascript"),
            ("mjs", "text/javascript"),
            ("cjs", "application/node"),
            ("map", "application/json"),
            ("md", "text/markdown"),
            ("yml", "text/yaml"),
            ("zip", "application/zip"),
            ("3g2", "video/3gpp2"),
            ("wasm", "application/wasm"),
            ("avif", "image/avif"),
            ("jxl", "image/jxl"),
            ("opus", "audio/ogg"),
            ("pjpeg", "application/octet-stream"),
        ] {
            assert_eq!(asset_mime(ext), mime, "{ext}");
        }
        assert_eq!(MIMES.len(), 438 + 4);
        for pair in MIMES.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "{:?} before {:?}",
                pair[0].0,
                pair[1].0
            );
        }
        for (ext, mime) in MIMES {
            assert_eq!(asset_mime(ext), *mime, "{ext}");
        }
    }
}
