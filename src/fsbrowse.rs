//! Server-side directory browsing, so the board can offer its own folder
//! picker instead of asking the desktop for one.
//!
//! Why this exists: a web page cannot obtain an absolute path (`<input
//! type=file>` gives `C:\fakepath\…` and a copy of the files), and the native
//! portal chooser is a *separate process's* window, so it can only be raised
//! above the browser when the browser hands over an `xdg_foreign` handle —
//! something Firefox/Zen cannot do from web content. The result is a dialog
//! that opens behind the browser. This module makes the picker part of the page
//! instead: the server owns the filesystem, so it lists it, and the answer is
//! identical on Linux, Windows and macOS.
//!
//! Everything here is read-only and deliberately dumb: no recursion, no file
//! contents, and a hard cap on entries so a directory with 50 000 children
//! cannot stall the board.

use anyhow::Result;
use serde::Serialize;
use std::path::{Component, Path, PathBuf};

/// Most entries returned for one directory. Beyond this the listing is marked
/// truncated; the UI says so rather than pretending the folder is smaller.
const MAX_ENTRIES: usize = 500;

#[derive(Debug, Serialize)]
pub struct Entry {
    pub name: String,
    /// Absolute path, already joined — the UI never builds paths itself.
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct Listing {
    /// The directory that was listed, absolute and normalised.
    pub path: String,
    /// Parent directory, or null at the filesystem root.
    pub parent: Option<String>,
    /// One `Entry` per immediate sub-directory. Files are not listed: this is a
    /// folder chooser, so showing files would only be noise.
    pub dirs: Vec<Entry>,
    /// True when there were more directories than [`MAX_ENTRIES`].
    pub truncated: bool,
    /// True when the current directory is a git repository root, so the board
    /// can mark it — the overwhelmingly common thing you want to pick.
    pub is_git_root: bool,
}

/// Quick-access shortcuts for the top of the picker. Only paths that exist are
/// returned, so an untouched system shows no dead links.
pub fn places() -> Vec<Entry> {
    let home = home_dir();
    let mut out: Vec<Entry> = Vec::new();
    let mut push = |name: &str, p: PathBuf| {
        if p.is_dir() {
            out.push(Entry {
                name: name.to_string(),
                path: p.display().to_string(),
            });
        }
    };
    if let Some(home) = &home {
        push("Home", home.clone());
        push("Projects", home.join("Projects"));
        push("Documents", home.join("Documents"));
        push("Downloads", home.join("Downloads"));
        // A repo on the desktop is a normal thing here; /mnt and /media would
        // be guesses, so they are left to the tree.
        push("Desktop", home.join("Desktop"));
    }
    push("Root", PathBuf::from("/"));
    out
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
}

/// List the immediate sub-directories of `path`.
///
/// `path` may be empty, `~`, or relative: all three mean "start somewhere
/// sensible" rather than erroring at the user for typing nothing.
pub fn list(path: &str) -> Result<Listing> {
    let dir = resolve(path)?;

    let is_git_root = dir.join(".git").exists();
    let mut dirs: Vec<Entry> = Vec::new();
    let mut truncated = false;

    let read = std::fs::read_dir(&dir);
    match read {
        Ok(entries) => {
            for entry in entries.flatten() {
                // `file_type()` avoids following symlinks; a broken symlink is
                // simply not a directory and drops out here.
                let Ok(ft) = entry.file_type() else { continue };
                let is_dir = if ft.is_symlink() {
                    entry.path().is_dir()
                } else {
                    ft.is_dir()
                };
                if !is_dir {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                // Hidden directories (`.git`, `.cache`) would bury the useful
                // ones. They are reachable by typing the path, and `.`/`..` are
                // never entries on any platform we care about.
                if name.starts_with('.') {
                    continue;
                }
                if dirs.len() >= MAX_ENTRIES {
                    truncated = true;
                    break;
                }
                dirs.push(Entry {
                    name,
                    path: entry.path().display().to_string(),
                });
            }
        }
        // A directory we cannot read is not a server error: the UI shows the
        // path with an explanation and the user picks the parent.
        Err(e) => {
            return Ok(Listing {
                path: dir.display().to_string(),
                parent: dir.parent().map(|p| p.display().to_string()),
                dirs: Vec::new(),
                truncated: false,
                is_git_root: false,
                ..Default::default()
            });
        }
    }

    dirs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    Ok(Listing {
        parent: dir
            .parent()
            .map(|p| p.display().to_string())
            .filter(|_| dir != Path::new("/")),
        path: dir.display().to_string(),
        dirs,
        truncated,
        is_git_root,
    })
}

impl Default for Listing {
    fn default() -> Self {
        Self {
            path: String::new(),
            parent: None,
            dirs: Vec::new(),
            truncated: false,
            is_git_root: false,
        }
    }
}

/// Turn whatever the UI sent into an absolute, existing directory.
///
/// Empty and `~` mean home. A relative path is taken relative to home, which is
/// what someone typing `Projects/bureau` expects. The result is normalised so
/// `..` segments cannot produce `/home/a/../b` in the response — the UI shows
/// that string back to the user.
fn resolve(raw: &str) -> Result<PathBuf> {
    let raw = raw.trim();
    let home = home_dir().unwrap_or_else(|| PathBuf::from("/"));

    let candidate = if raw.is_empty() || raw == "~" {
        home.clone()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            home.join(p)
        }
    };

    // Normalise lexically: no filesystem calls, so a missing path is reported
    // as itself rather than as its canonical parent.
    let mut out = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::ParentDir => {
                // Never climb above the root.
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }

    if !out.is_dir() {
        anyhow::bail!("not a directory: {}", out.display());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "bureau-fs-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn lists_only_directories_and_skips_hidden_ones() {
        let root = tmp();
        std::fs::create_dir(root.join("alpha")).unwrap();
        std::fs::create_dir(root.join("Beta")).unwrap();
        std::fs::create_dir(root.join(".hidden")).unwrap();
        std::fs::write(root.join("a-file.txt"), "x").unwrap();

        let l = list(root.to_str().unwrap()).unwrap();
        let names: Vec<&str> = l.dirs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "Beta"], "case-insensitive sort, dirs only");
        assert!(!l.truncated);
        assert!(l.parent.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_absolute_path_is_returned_normalised() {
        let root = tmp();
        std::fs::create_dir(root.join("inner")).unwrap();
        // `.../inner/..` must come back as the clean directory, not with `..`.
        let messy = format!("{}/inner/..", root.display());
        let l = list(&messy).unwrap();
        assert_eq!(l.path, root.display().to_string());
        assert!(!l.path.contains(".."));

        // And going up from a child finds the parent.
        let child = list(root.join("inner").to_str().unwrap()).unwrap();
        assert_eq!(child.parent.unwrap(), root.display().to_string());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_directory_is_an_error_not_a_panic() {
        assert!(list("/definitely/not/here/bureau").is_err());
    }

    #[test]
    fn the_root_has_no_parent() {
        let l = list("/").unwrap();
        assert!(l.parent.is_none(), "root must not offer a parent");
    }
}
