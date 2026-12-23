// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Raphael Amorim

//! The workspace archive an app hands the server: a tar, gzip-compressed or
//! plain, unpacked under one directory. An entry that would land outside it
//! (an absolute path, a `..`, a link whose target leaves the tree) is left
//! out and counted, never written: the archive comes over the network.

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
    for entry in tar.entries().context("cannot read the archive")? {
        let mut entry = entry.context("cannot read an archive entry")?;
        let path = entry.path().context("an entry has no path")?.into_owned();
        let link = entry.link_name().ok().flatten().map(|l| l.into_owned());
        if !stays_inside(&path, link.as_deref()) {
            done.skipped += 1;
            continue;
        }
        if entry
            .unpack_in(&dest)
            .with_context(|| format!("cannot unpack {}", path.display()))?
        {
            done.entries += 1;
        } else {
            done.skipped += 1;
        }
    }
    Ok(done)
}

/// Whether an entry at `path` (relative to the destination) lands inside it,
/// and so does the target of a link it is: a target is resolved against the
/// entry's directory, lexically, and must never climb past the destination.
/// A hard link's target is an archive path, resolved from the root.
fn stays_inside(path: &Path, link: Option<&Path>) -> bool {
    let Some(at) = normalize(Path::new(""), path) else {
        return false;
    };
    match link {
        None => true,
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
            Some(Path::new("../typescript/bin/tsc"))
        ));
        assert!(stays_inside(Path::new("a/b/c.txt"), None));
        assert!(stays_inside(Path::new("./a/./b"), None));
    }

    #[test]
    fn an_escape_is_refused() {
        assert!(!stays_inside(Path::new("../evil"), None));
        assert!(!stays_inside(Path::new("/etc/passwd"), None));
        assert!(!stays_inside(Path::new("a/../../evil"), None));
        assert!(!stays_inside(
            Path::new("node_modules/.bin/sh"),
            Some(Path::new("../../../bin/sh"))
        ));
        assert!(!stays_inside(Path::new("link"), Some(Path::new("/etc"))));
    }

    #[test]
    fn a_link_may_climb_as_far_as_its_own_directory_goes() {
        assert!(stays_inside(
            Path::new("a/b/link"),
            Some(Path::new("../../x"))
        ));
        assert!(!stays_inside(
            Path::new("a/b/link"),
            Some(Path::new("../../../x"))
        ));
    }
}
