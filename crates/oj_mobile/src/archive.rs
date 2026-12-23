// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The workspace archive an app hands the server: a tar, gzip-compressed or
//! plain, unpacked under one directory. An entry that would land outside it
//! (an absolute path, a `..`, a link whose target leaves the tree) is left
//! out and counted, never written: the archive comes over the network. A
//! link is checked twice: by its spelling before it is written, and by what
//! it resolves to once the whole archive is down, since a link through an
//! earlier link can point where its spelling does not say.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::Context;

/// What an unpack did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Unpacked {
    /// Entries written: files, directories and links.
    pub entries: usize,
    /// Entries left out because they would have landed outside the destination.
    pub skipped: usize,
}

/// Unpacks `archive` (tar, gzip-compressed when it starts with gzip's magic)
/// under `dest`, which is created when missing. Existing files are replaced.
pub fn unpack(archive: &Path, dest: &Path) -> anyhow::Result<Unpacked> {
    let file = std::fs::File::open(archive)
        .with_context(|| format!("cannot open {}", archive.display()))?;
    let mut reader = std::io::BufReader::new(file);
    let magic = {
        let buf = std::io::BufRead::fill_buf(&mut reader)?;
        buf.len() >= 2 && buf[0] == 0x1f && buf[1] == 0x8b
    };
    let reader: Box<dyn Read> = if magic {
        Box::new(flate2::read::GzDecoder::new(reader))
    } else {
        Box::new(reader)
    };
    std::fs::create_dir_all(dest).with_context(|| format!("cannot create {}", dest.display()))?;
    let dest = dest
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", dest.display()))?;
    let mut tar = tar::Archive::new(reader);
    tar.set_overwrite(true);
    tar.set_preserve_permissions(true);
    tar.set_preserve_mtime(true);
    tar.set_unpack_xattrs(false);
    let mut done = Unpacked::default();
    let mut links: Vec<PathBuf> = Vec::new();
    for entry in tar.entries().context("cannot read the archive")? {
        let mut entry = entry.context("cannot read an archive entry")?;
        let path = entry.path().context("an entry has no path")?.into_owned();
        let kind = entry.header().entry_type();
        let link = entry.link_name().ok().flatten().map(|l| l.into_owned());
        if !stays_inside(&path, link.as_deref(), kind.is_hard_link()) {
            done.skipped += 1;
            continue;
        }
        let is_link = kind.is_symlink() || kind.is_hard_link();
        match entry.unpack_in(&dest) {
            Ok(true) => {
                done.entries += 1;
                if kind.is_symlink() {
                    links.push(dest.join(&path));
                }
            }
            Ok(false) => done.skipped += 1,
            // tar's own check refused a link (a target through the tree
            // that leaves it, a hard link to nothing yet): one entry fewer,
            // not a failed workspace.
            Err(_) if is_link => done.skipped += 1,
            Err(err) => {
                return Err(err).with_context(|| format!("cannot unpack {}", path.display()))
            }
        }
    }
    // A link's spelling was checked against the tree as the archive names
    // it; the tree as written may differ where a link sits on its way.
    for link in links {
        let inside = std::fs::canonicalize(&link).is_ok_and(|real| real.starts_with(&dest));
        if !inside && std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
            let _ = std::fs::remove_file(&link);
            done.entries -= 1;
            done.skipped += 1;
        }
    }
    Ok(done)
}

/// Whether an entry at `path` (relative to the destination) lands inside it,
/// and so does the target of a link it is: a symlink's target is resolved
/// against the entry's directory, lexically, and must never climb past the
/// destination; a hard link's target is an archive path, resolved from the
/// root.
fn stays_inside(path: &Path, link: Option<&Path>, hard: bool) -> bool {
    let Some(at) = normalize(Path::new(""), path) else {
        return false;
    };
    match link {
        None => true,
        Some(target) if hard => normalize(Path::new(""), target).is_some(),
        Some(target) => {
            let from = at.parent().unwrap_or(Path::new(""));
            normalize(from, target).is_some()
        }
    }
}

/// `base/path` with `.` and `..` folded, or None when it is absolute, names a
/// drive or climbs above the root.
fn normalize(base: &Path, path: &Path) -> Option<PathBuf> {
    let mut out: Vec<std::ffi::OsString> = base
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_os_string()),
            _ => None,
        })
        .collect();
    for c in path.components() {
        match c {
            Component::Normal(n) => out.push(n.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out.iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_link_inside_the_tree_stays() {
        assert!(stays_inside(
            Path::new("node_modules/.bin/tsc"),
            Some(Path::new("../typescript/bin/tsc")),
            false
        ));
        assert!(stays_inside(Path::new("a/b/c.txt"), None, false));
        assert!(stays_inside(Path::new("./a/./b"), None, false));
    }

    #[test]
    fn an_escape_is_refused() {
        assert!(!stays_inside(Path::new("../evil"), None, false));
        assert!(!stays_inside(Path::new("/etc/passwd"), None, false));
        assert!(!stays_inside(Path::new("a/../../evil"), None, false));
        assert!(!stays_inside(
            Path::new("node_modules/.bin/sh"),
            Some(Path::new("../../../bin/sh")),
            false
        ));
        assert!(!stays_inside(
            Path::new("link"),
            Some(Path::new("/etc")),
            false
        ));
    }

    #[test]
    fn a_link_may_climb_as_far_as_its_own_directory_goes() {
        assert!(stays_inside(
            Path::new("a/b/link"),
            Some(Path::new("../../x")),
            false
        ));
        assert!(!stays_inside(
            Path::new("a/b/link"),
            Some(Path::new("../../../x")),
            false
        ));
    }

    #[test]
    fn a_hard_link_names_an_archive_path_from_the_root() {
        assert!(stays_inside(Path::new("a/l"), Some(Path::new("x/y")), true));
        assert!(!stays_inside(
            Path::new("a/l"),
            Some(Path::new("../x")),
            true
        ));
        assert!(!stays_inside(Path::new("a/l"), Some(Path::new("/x")), true));
    }
}
