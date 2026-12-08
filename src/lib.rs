#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-fstab-generator: fstab parse/generate/validate backend.
//!
//! Real implementation on top of `findmnt`/`blkid` output and the
//! persistent-name discovery in `persist` (by-uuid/by-label/by-partuuid
//! symlinks). Parses `/etc/fstab` entries (device, mountpoint, fstype,
//! options, dump, passno), generates entries for currently-mounted
//! real filesystems, and validates fsck pass ordering (root = 1,
//! others = 2).

pub mod persist;
pub use persist::{rewrite_fstab, PersistError, PersistentNamer};

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One fstab entry (6 fields, options comma-separated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FstabEntry {
    /// Device/source field (`UUID=…`, `/dev/…`, `LABEL=…`, `none`).
    pub device: String,
    /// Mount point.
    pub mountpoint: String,
    /// Filesystem type.
    pub fstype: String,
    /// Mount options (already comma-joined).
    pub options: String,
    /// fsck dump flag (0/1/2).
    pub dump: u32,
    /// fsck pass number (0/1/2).
    pub passno: u32,
}

impl FstabEntry {
    /// Render as a single fstab line.
    pub fn render(&self) -> String {
        format!(
            "{} {} {} {} {} {}",
            self.device, self.mountpoint, self.fstype, self.options, self.dump, self.passno
        )
    }
}

#[derive(Debug)]
pub enum FstabError {
    Io(std::io::Error),
    Parse { line: usize, text: String },
    Backend { tool: &'static str, stderr: String },
    InvalidPass { mountpoint: String, passno: u32 },
}

impl fmt::Display for FstabError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Parse { line, text } => {
                write!(f, "fstab line {line}: expected 6 fields, got {text:?}")
            }
            Self::Backend { tool, stderr } => write!(f, "{tool}: {}", stderr.trim()),
            Self::InvalidPass { mountpoint, passno } => {
                write!(f, "{mountpoint}: invalid fsck pass {passno}")
            }
        }
    }
}

impl std::error::Error for FstabError {}

impl From<std::io::Error> for FstabError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<PersistError> for FstabError {
    fn from(e: PersistError) -> Self {
        match e {
            PersistError::Io(io) => Self::Io(io),
            PersistError::BadFstabLine { line, text } => Self::Parse { line, text },
        }
    }
}

/// Filesystems that should never get an fstab entry.
const SKIP_FSTYPES: &[&str] = &[
    "autofs",
    "binfmt_misc",
    "bpf",
    "cgroup",
    "cgroup2",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nsfs",
    "overlay",
    "proc",
    "pstore",
    "ramfs",
    "rpc_pipefs",
    "securityfs",
    "selinuxfs",
    "sysfs",
    "tracefs",
    "tmpfs",
];

/// Filesystems that are mounts but not block-backed (no fstab entry).
const SKIP_SOURCES: &[&str] = &[
    "udev", "tmpfs", "proc", "sysfs", "cgroup2", "devpts", "none",
];

/// Parse fstab text into entries, skipping comments/blank lines.
/// Lines with <6 fields are an error.
pub fn parse_fstab(text: &str) -> Result<Vec<FstabEntry>, FstabError> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = t.split_whitespace().collect();
        if fields.len() < 6 {
            return Err(FstabError::Parse {
                line: i + 1,
                text: line.to_string(),
            });
        }
        out.push(FstabEntry {
            device: fields[0].to_string(),
            mountpoint: fields[1].to_string(),
            fstype: fields[2].to_string(),
            options: fields[3].to_string(),
            dump: fields[4].parse().unwrap_or(0),
            passno: fields[5].parse().unwrap_or(0),
        });
    }
    Ok(out)
}

/// Render entries to fstab text (one per line).
pub fn render_fstab(entries: &[FstabEntry]) -> String {
    let mut s = String::new();
    for e in entries {
        s.push_str(&e.render());
        s.push('\n');
    }
    s
}

/// Read and parse an fstab file (missing file → empty list).
pub fn read_fstab(path: &Path) -> Result<Vec<FstabEntry>, FstabError> {
    match std::fs::read_to_string(path) {
        Ok(t) => parse_fstab(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Validate fsck ordering: exactly one root entry may have pass 1;
/// pass numbers must be 0–2; btrfs/ZFS may use 0.
pub fn validate(entries: &[FstabEntry]) -> Result<(), FstabError> {
    let mut root_pass1 = 0usize;
    for e in entries {
        if e.passno > 2 {
            return Err(FstabError::InvalidPass {
                mountpoint: e.mountpoint.clone(),
                passno: e.passno,
            });
        }
        if e.mountpoint == "/" && e.passno == 1 {
            root_pass1 += 1;
        }
    }
    if root_pass1 > 1 {
        return Err(FstabError::InvalidPass {
            mountpoint: "/".into(),
            passno: 1,
        });
    }
    Ok(())
}

/// fstab generator backend — wraps `findmnt`, `blkid`-style device
/// discovery via [`PersistentNamer`], and file I/O.
pub struct FstabGenerator {
    fstab_path: PathBuf,
    findmnt_bin: PathBuf,
    blkid_bin: PathBuf,
}

impl FstabGenerator {
    pub fn new() -> Self {
        Self {
            fstab_path: std::env::var_os("SIGMAOS_FSTAB")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/fstab")),
            findmnt_bin: std::env::var_os("SIGMAOS_FINDMNT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("findmnt")),
            blkid_bin: std::env::var_os("SIGMAOS_BLKID")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("blkid")),
        }
    }

    pub fn fstab_path(&self) -> &Path {
        &self.fstab_path
    }

    /// Read + parse the configured fstab.
    pub fn entries(&self) -> Result<Vec<FstabEntry>, FstabError> {
        read_fstab(&self.fstab_path)
    }

    /// `findmnt -bno SOURCE,TARGET,FSTYPE,OPTIONS` — real mounted
    /// block-backed filesystems, one TSV line each.
    pub fn mounted_filesystems(&self) -> Result<Vec<MountedFs>, FstabError> {
        let out = Command::new(&self.findmnt_bin)
            .args(["-bno", "SOURCE,TARGET,FSTYPE,OPTIONS"])
            .output()
            .map_err(|_| FstabError::Backend {
                tool: "findmnt",
                stderr: "not found".into(),
            })?;
        if !out.status.success() {
            return Err(FstabError::Backend {
                tool: "findmnt",
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        let mut out_v = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 4 {
                continue;
            }
            let source = f[0];
            let fstype = f[2];
            if SKIP_SOURCES.contains(&source) || SKIP_FSTYPES.contains(&fstype) {
                continue;
            }
            if !source.starts_with("/dev/") && !source.contains(':') {
                continue; // pseudo source
            }
            out_v.push(MountedFs {
                source: source.to_string(),
                target: f[1].to_string(),
                fstype: fstype.to_string(),
                options: f[3].to_string(),
            });
        }
        Ok(out_v)
    }

    /// `blkid` probe of a device node — returns (TYPE=…, UUID=…) pairs.
    pub fn probe_device(&self, device: &Path) -> Result<Vec<(String, String)>, FstabError> {
        let out = Command::new(&self.blkid_bin)
            .arg("-p")
            .arg("-o")
            .arg("export")
            .arg(device)
            .output()
            .map_err(|_| FstabError::Backend {
                tool: "blkid",
                stderr: "not found".into(),
            })?;
        if !out.status.success() {
            return Err(FstabError::Backend {
                tool: "blkid",
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        let mut pairs = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some((k, v)) = line.split_once('=') {
                pairs.push((k.to_string(), v.trim_matches('"').to_string()));
            }
        }
        Ok(pairs)
    }

    /// Generate fstab entries for all real mounted filesystems,
    /// resolving device paths to persistent `UUID=`/`LABEL=` sources
    /// via [`PersistentNamer::discover`] under `root`.
    pub fn generate(&self, root: &Path) -> Result<Vec<FstabEntry>, FstabError> {
        let namer = PersistentNamer::discover(root)?;
        let mut entries = Vec::new();
        for m in self.mounted_filesystems()? {
            let device = namer
                .name_for(&m.source)
                .map(str::to_string)
                .unwrap_or_else(|| m.source.clone());
            let passno = if m.target == "/" { 1 } else { 2 };
            let dump = if m.fstype == "btrfs" || m.fstype == "zfs" {
                0
            } else {
                1
            };
            entries.push(FstabEntry {
                device,
                mountpoint: m.target,
                fstype: m.fstype,
                options: m.options,
                dump,
                passno,
            });
        }
        validate(&entries)?;
        Ok(entries)
    }

    /// Write generated entries to the fstab path (creates parent).
    pub fn write(&self, entries: &[FstabEntry]) -> Result<(), FstabError> {
        if let Some(p) = self.fstab_path.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::write(&self.fstab_path, render_fstab(entries))?;
        Ok(())
    }
}

impl Default for FstabGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// One row from `findmnt -bno SOURCE,TARGET,FSTYPE,OPTIONS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedFs {
    pub source: String,
    pub target: String,
    pub fstype: String,
    pub options: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_roundtrip() {
        let text = "# comment\nUUID=abcd / ext4 defaults 0 1\nproc /proc proc defaults 0 0\n";
        let es = parse_fstab(text).unwrap();
        assert_eq!(es.len(), 2);
        assert_eq!(es[0].device, "UUID=abcd");
        assert_eq!(es[0].passno, 1);
        assert_eq!(
            render_fstab(&es),
            "UUID=abcd / ext4 defaults 0 1\nproc /proc proc defaults 0 0\n"
        );
    }

    #[test]
    fn test_parse_bad_line() {
        let err = parse_fstab("/dev/sda1 / ext4\n").unwrap_err();
        assert!(matches!(err, FstabError::Parse { line: 1, .. }));
    }

    #[test]
    fn test_validate_pass_ordering() {
        let es = vec![
            FstabEntry {
                device: "UUID=a".into(),
                mountpoint: "/".into(),
                fstype: "ext4".into(),
                options: "defaults".into(),
                dump: 1,
                passno: 1,
            },
            FstabEntry {
                device: "UUID=b".into(),
                mountpoint: "/home".into(),
                fstype: "xfs".into(),
                options: "defaults".into(),
                dump: 1,
                passno: 2,
            },
        ];
        assert!(validate(&es).is_ok());
        let bad = vec![FstabEntry {
            passno: 3,
            ..es[0].clone()
        }];
        assert!(validate(&bad).is_err());
    }

    #[test]
    fn test_generate_with_stub_findmnt() {
        // Stub findmnt emitting one real mount + one pseudo fs.
        let dir = std::env::temp_dir().join(format!("fstab-gen2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("findmnt");
        std::fs::write(
            &stub,
            "#!/bin/sh\nprintf '/dev/sda1\\t/\\text4\\trw,relatime\\nproc\\t/proc\\tproc\\trw\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let gen = FstabGenerator {
            fstab_path: dir.join("fstab"),
            findmnt_bin: stub,
            blkid_bin: PathBuf::from("/bin/true"),
        };
        let es = gen.generate(&dir).unwrap();
        assert_eq!(es.len(), 1);
        assert_eq!(es[0].mountpoint, "/");
        assert_eq!(es[0].passno, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
