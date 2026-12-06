//! Persistent device naming for fstab generation.
//!
//! `/dev/sda1`-style names change between boots; fstab should use
//! `UUID=`/`LABEL=`/`PARTUUID=` sources resolved through
//! `/dev/disk/by-uuid`, `/dev/disk/by-label`, `/dev/disk/by-partuuid`.
//! This module discovers those symlinks under a root (live `/` or a
//! mounted target like `/mnt`) and rewrites fstab device fields to the
//! persistent form — the job `genfstab`/`fstab-generator` units do at
//! boot and install time.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Errors from persistent-name discovery or fstab rewriting.
#[derive(Debug)]
pub enum PersistError {
    Io(std::io::Error),
    /// fstab line that isn't a comment/blank but has < 6 fields.
    BadFstabLine {
        line: usize,
        text: String,
    },
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PersistError::Io(e) => write!(f, "i/o error: {e}"),
            PersistError::BadFstabLine { line, text } => {
                write!(f, "fstab line {line}: expected 6 fields, got {text:?}")
            }
        }
    }
}
impl std::error::Error for PersistError {}
impl From<std::io::Error> for PersistError {
    fn from(e: std::io::Error) -> Self {
        PersistError::Io(e)
    }
}

/// Maps canonical device paths (e.g. `/dev/sda1`) to persistent fstab
/// sources (`UUID=…`, `LABEL=…`, `PARTUUID=…`).
#[derive(Debug, Default, Clone)]
pub struct PersistentNamer {
    /// device path (no `/dev/` prefix handling — keys are full paths
    /// like `/dev/sda1`) → fstab source string.
    map: BTreeMap<String, String>,
}

impl PersistentNamer {
    /// Discover persistent names under `root` (use `/` for the live
    /// system, `/mnt` etc. for a target). Scans
    /// `dev/disk/by-uuid`, `by-label`, `by-partuuid`; each symlink's
    /// name becomes the source value and its resolved target the key.
    /// Later directories win on conflict (by-partuuid > by-label >
    /// by-uuid is NOT guaranteed — first match per device kept in scan
    /// order uuid, label, partuuid so label/partuuid override uuid).
    pub fn discover(root: &Path) -> Result<Self, PersistError> {
        let mut namer = Self::default();
        // Order matters: partuuid/label are more stable than uuid for
        // some setups; scan uuid first so later scans override.
        for (dir_name, prefix) in [
            ("by-uuid", "UUID="),
            ("by-label", "LABEL="),
            ("by-partuuid", "PARTUUID="),
        ] {
            let dir = root.join("dev/disk").join(dir_name);
            let entries = match fs::read_dir(&dir) {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            for ent in entries.flatten() {
                let link = ent.path();
                let Ok(target) = fs::read_link(&link) else {
                    continue;
                };
                // Symlink targets are relative to the link's parent dir
                // (dev/disk/by-*/).
                let link_dir = link.parent().unwrap_or(root);
                let dev = normalize_dev_path(link_dir, &target, root);
                let file_name = ent.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                namer.map.insert(dev, format!("{prefix}{name}"));
            }
        }
        Ok(namer)
    }

    /// Look up a persistent source for a device path. Accepts the
    /// device as written in fstab (`/dev/sda1`) or a `/dev/disk/by-*`
    /// symlink path.
    pub fn name_for(&self, device: &str) -> Option<&str> {
        self.map.get(device).map(String::as_str)
    }

    /// Number of mappings discovered.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Resolve a `by-*` symlink target (relative like `../../sda1` or
/// absolute) to a canonical device path. `link_dir` is the directory
/// containing the symlink (already under `root`).
fn normalize_dev_path(link_dir: &Path, target: &Path, root: &Path) -> String {
    let joined = if target.is_absolute() {
        // Absolute symlink targets already include the runtime /dev path;
        // under a chroot root they may be prefixed with `root` — strip it.
        let s = target.to_string_lossy();
        if let Some(rest) = s.strip_prefix(&format!("{}/", root.display())) {
            PathBuf::from("/").join(rest)
        } else {
            target.to_path_buf()
        }
    } else {
        link_dir.join(target)
    };
    let mut comps: Vec<&str> = Vec::new();
    for c in joined.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                comps.pop();
            }
            std::path::Component::Normal(s) => comps.push(s.to_str().unwrap_or("")),
            _ => {}
        }
    }
    let joined_str = format!("/{}", comps.join("/"));
    // Strip the chroot root prefix so the result is a runtime path.
    let root_str = root.to_string_lossy().trim_end_matches('/').to_string();
    if root_str != "/" {
        if let Some(rest) = joined_str.strip_prefix(&root_str) {
            return rest.to_string(); // rest already starts with '/'
        }
    }
    joined_str
}

/// Rewrite fstab text, replacing block-device paths with persistent
/// `UUID=`/`LABEL=`/`PARTUUID=` sources where a mapping exists.
/// Comments and blank lines are preserved verbatim; entries already
/// using `UUID=`/`LABEL=`/`PARTUUID=`/`/dev/disk/` sources pass through.
/// Returns `(new_text, changed_count)`.
pub fn rewrite_fstab(text: &str, namer: &PersistentNamer) -> Result<(String, usize), PersistError> {
    let mut out = String::with_capacity(text.len());
    let mut changed = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        // Preserve leading whitespace (rare but legal).
        let (indent, rest) = line.split_at(line.len() - trimmed.len());
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 6 {
            return Err(PersistError::BadFstabLine {
                line: idx + 1,
                text: line.to_string(),
            });
        }
        let device = fields[0];
        let replacement = if is_persistent_source(device) {
            None
        } else {
            namer.name_for(device)
        };
        if let Some(src) = replacement {
            changed += 1;
            let mut fields = fields;
            fields[0] = src;
            // Rebuild with single spaces — fstab is whitespace-separated.
            out.push_str(indent);
            out.push_str(&fields.join(" "));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    Ok((out, changed))
}

/// Whether a device field is already a persistent/virtual source.
fn is_persistent_source(device: &str) -> bool {
    device.starts_with("UUID=")
        || device.starts_with("LABEL=")
        || device.starts_with("PARTUUID=")
        || device.starts_with("PARTLABEL=")
        || device.starts_with('/') && !device.starts_with("/dev/")
        || device == "none"
        || device == "tmpfs"
        || device.contains(':') // zfs datasets, nfs server:/share, etc.
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_root(base: &Path) {
        let uuid_dir = base.join("dev/disk/by-uuid");
        let label_dir = base.join("dev/disk/by-label");
        fs::create_dir_all(&uuid_dir).unwrap();
        fs::create_dir_all(&label_dir).unwrap();
        // Symlink ../../sda1 relative to dev/disk/by-uuid → dev/sda1.
        std::os::unix::fs::symlink("../../sda1", uuid_dir.join("abcd-1234")).unwrap();
        std::os::unix::fs::symlink("../../sdb1", label_dir.join("ROOTFS")).unwrap();
    }

    #[test]
    fn discover_maps_devices_aaa() {
        // Arrange
        let tmp = std::env::temp_dir().join(format!("fstab-gen-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fake_root(&tmp);
        // Act
        let namer = PersistentNamer::discover(&tmp).unwrap();
        // Assert
        assert_eq!(namer.name_for("/dev/sda1"), Some("UUID=abcd-1234"));
        assert_eq!(namer.name_for("/dev/sdb1"), Some("LABEL=ROOTFS"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rewrite_substitutes_and_preserves_aaa() {
        // Arrange
        let mut namer = PersistentNamer::default();
        namer
            .map
            .insert("/dev/sda1".into(), "UUID=abcd-1234".into());
        namer.map.insert("/dev/sdb1".into(), "LABEL=ROOTFS".into());
        let fstab = "# comment\n/dev/sda1 / ext4 defaults 0 1\nUUID=already /boot vfat defaults 0 2\nproc /proc proc defaults 0 0\n/dev/sdb1 none swap sw 0 0\n/dev/sdc1 none swap sw 0 0\n";
        // Act
        let (out, changed) = rewrite_fstab(fstab, &namer).unwrap();
        // Assert
        assert_eq!(changed, 2);
        assert!(out.contains("UUID=abcd-1234 / ext4 defaults 0 1"));
        assert!(out.contains("LABEL=ROOTFS"));
        assert!(out.contains("UUID=already /boot")); // untouched
        assert!(out.contains("proc /proc proc")); // pseudo untouched
        assert!(out.contains("# comment"));
    }

    #[test]
    fn rewrite_rejects_bad_line_aaa() {
        // Arrange
        let namer = PersistentNamer::default();
        // Act / Assert
        assert!(matches!(
            rewrite_fstab("/dev/sda1 / ext4\n", &namer),
            Err(PersistError::BadFstabLine { .. })
        ));
    }

    #[test]
    fn discover_missing_dirs_is_empty_aaa() {
        // Arrange
        let tmp = std::env::temp_dir().join(format!("fstab-gen-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // Act / Assert
        assert!(PersistentNamer::discover(&tmp).unwrap().is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }
}
