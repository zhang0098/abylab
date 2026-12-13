//! `abylab --uninstall`: take back what install.sh put on this machine.
//!
//! Two halves, two questions: the data half is [`crate::data`]'s (the entries
//! this program saved under the aby home), and the program half is the binary
//! (or binaries) this machine has. The caller deletes only what it listed
//! first, only what this program owns, and only after the user says so — "keep
//! the data, remove the program" is the point of asking the two halves
//! separately.
//!
//! The program half's rules:
//!
//! - every `abylab` on `$PATH` is a target, plus the running executable
//!   (`std::env::current_exe`) and the installer's default `~/.local/bin`;
//! - a symlink goes together with the file it points at (bounded: a link loop
//!   must not hang);
//! - a file another installer owns (Homebrew, Nix) is reported, never removed;
//! - a copy in cargo's bin directory goes through `cargo uninstall`, so the
//!   bookkeeping in `~/.cargo/.crates.toml` goes with it.
//!
//! One thing this command deliberately does not do: edit the PATH block
//! install.sh appended to a shell startup file. That file belongs to the user,
//! so it is left byte for byte alone — the stale PATH entry is harmless once
//! the binary is gone, and can be removed by hand.

use std::path::{Path, PathBuf};

/// The name install.sh installs the binary as. Only a file that is still
/// called this is ours to delete; a renamed or reshaped path is not.
pub const BIN_NAME: &str = "abylab";

/// The cargo package `cargo install` installs, for copies in cargo's bin.
pub const CARGO_PKG: &str = "abylab-tui";

/// How many symlink hops to follow before giving up. A loop must not hang the
/// command, and no real install is this deep.
const MAX_LINK_HOPS: usize = 20;

/// Where [`scan`] looks. Every input is passed in: the launcher reads the
/// environment once and tests pin whatever they need, so a scan can never
/// wander into a real home or PATH on its own.
#[derive(Clone, Debug, Default)]
pub struct ScanInput {
    /// The running executable, as `std::env::current_exe` reports it.
    pub current_exe: Option<PathBuf>,
    /// Directories that may hold a file called `abylab`: the `$PATH` entries,
    /// the installer's default `~/.local/bin`, and `$ABYLAB_BIN_DIR`.
    pub dirs: Vec<PathBuf>,
    /// cargo's bin directory. A binary in there is removed through
    /// `cargo uninstall`, with the bookkeeping that goes with it.
    pub cargo_bin: Option<PathBuf>,
}

/// One binary the command removes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramBin {
    pub path: PathBuf,
    /// In cargo's bin directory: `cargo uninstall` has to take it.
    pub cargo: bool,
    /// Apparent bytes of the file; a symlink counts as the link itself.
    pub bytes: u64,
}

/// Why a binary survives the command. The reason is printed, so the reader
/// learns what uninstall does *not* cover before it runs, not after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramKeepWhy {
    /// Another package manager owns the path (Homebrew cellar, Nix store).
    ForeignInstaller,
}

impl ProgramKeepWhy {
    pub fn note(self) -> &'static str {
        match self {
            Self::ForeignInstaller => "owned by another installer (Homebrew / Nix)",
        }
    }
}

/// One path the command leaves alone, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramKeep {
    pub path: PathBuf,
    pub why: ProgramKeepWhy,
}

/// What an uninstall would remove from the program half, and what it would
/// not: measured once, shown to the user, then handed to [`wipe`] — so what
/// was listed is what goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramPlan {
    pub bins: Vec<ProgramBin>,
    pub kept: Vec<ProgramKeep>,
}

impl ProgramPlan {
    /// No binary this command owns: the program half has no work to do.
    pub fn is_empty(&self) -> bool {
        self.bins.is_empty()
    }

    #[cfg(test)]
    pub fn bytes(&self) -> u64 {
        self.bins.iter().map(|bin| bin.bytes).sum()
    }
}

/// What a completed [`wipe`] did: binaries removed with the size the plan
/// promised, plus every path that refused to go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramOutcome {
    pub removed: usize,
    pub bytes: u64,
    /// `cargo uninstall` took the cargo-bin copies, bookkeeping included.
    pub cargo_uninstalled: bool,
    /// `cargo uninstall` was tried and did not work; the file was removed
    /// directly instead, so cargo's list may still name the package.
    pub cargo_failed: bool,
    /// `(path, reason)` — a partial wipe is reported per path, never summed up
    /// into a success.
    pub failures: Vec<(PathBuf, String)>,
}

/// Find every binary this machine has.
pub fn scan(input: &ScanInput) -> ProgramPlan {
    let mut plan = ProgramPlan::default();
    let mut queue: Vec<PathBuf> = Vec::new();
    if let Some(current) = &input.current_exe {
        queue.push(current.clone());
    }
    for dir in &input.dirs {
        if !dir.as_os_str().is_empty() {
            queue.push(dir.join(BIN_NAME));
        }
    }
    let cargo_bin_norm = input
        .cargo_bin
        .as_ref()
        .map(|dir| std::fs::canonicalize(dir).unwrap_or_else(|_| normalize_path(dir)));
    // A symlink is planned together with every hop and the file it lands on:
    // the shim on PATH is only half of it. Deduped by parent-canonicalized path
    // so `/bin/abylab` and `/usr/bin/abylab` on merged-/usr Linux count once.
    let mut seen: Vec<PathBuf> = Vec::new();
    while let Some(path) = queue.pop() {
        let dedup_key = resolve_entry(&path);
        if seen.contains(&dedup_key) {
            continue;
        }
        seen.push(dedup_key.clone());
        if path.file_name().and_then(|name| name.to_str()) != Some(BIN_NAME) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_dir() || (!ft.is_file() && !ft.is_symlink()) {
            continue;
        }
        if ft.is_symlink() && std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let chain = link_chain(&path);
        let chain_is_foreign = chain.iter().any(|hop| {
            foreign_installer(hop)
                || std::fs::canonicalize(hop)
                    .ok()
                    .is_some_and(|canon| foreign_installer(&canon))
        });
        if foreign_installer(&path) || chain_is_foreign {
            plan.kept.push(ProgramKeep {
                path,
                why: ProgramKeepWhy::ForeignInstaller,
            });
            continue;
        }
        let cargo = cargo_bin_norm.as_ref().is_some_and(|dir| {
            dedup_key.parent() == Some(dir.as_path()) || path.parent() == input.cargo_bin.as_deref()
        });
        plan.bins.push(ProgramBin {
            path: path.clone(),
            cargo,
            bytes: meta.len(),
        });
        for hop in chain {
            queue.push(hop);
        }
    }
    plan.bins.sort_by(|a, b| a.path.cmp(&b.path));
    plan.kept.sort_by(|a, b| a.path.cmp(&b.path));
    plan
}

/// Remove every binary the plan listed. A path that vanished since the scan is
/// not a failure (there is nothing left to delete); everything else that
/// refuses to go is named in [`ProgramOutcome::failures`].
pub fn wipe(plan: &ProgramPlan) -> ProgramOutcome {
    let mut outcome = ProgramOutcome::default();
    if plan.bins.iter().any(|bin| bin.cargo) {
        outcome.cargo_uninstalled = run_cargo_uninstall();
        outcome.cargo_failed = !outcome.cargo_uninstalled;
    }
    for bin in &plan.bins {
        match std::fs::remove_file(&bin.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Only count a missing file as removed when `cargo uninstall`
                // just deleted this cargo binary; an already-gone duplicate
                // must not be double-counted.
                if !(bin.cargo && outcome.cargo_uninstalled) {
                    continue;
                }
            }
            Err(error) => {
                outcome.failures.push((bin.path.clone(), error.to_string()));
                continue;
            }
        }
        outcome.removed += 1;
        outcome.bytes += bin.bytes;
    }
    outcome
}

/// `cargo uninstall abylab-tui` in cargo's own bin directory, so the entry in
/// `~/.cargo/.crates.toml` goes with the file. False when cargo is absent or
/// the package is not one cargo installed; the caller falls back to unlinking
/// the file directly and says so in the report.
fn run_cargo_uninstall() -> bool {
    std::process::Command::new("cargo")
        .arg("uninstall")
        .arg(CARGO_PKG)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Follow a symlink chain hop by hop, returning every intermediate link and
/// the final target so multi-hop shims (`A -> B -> C`) leave no dangling links
/// behind. Empty when `path` is not a symlink; bounded so a loop cannot hang.
fn link_chain(path: &Path) -> Vec<PathBuf> {
    let mut current = path.to_path_buf();
    let mut hops = Vec::new();
    while hops.len() < MAX_LINK_HOPS {
        let Ok(target) = std::fs::read_link(&current) else {
            break;
        };
        current = if target.is_absolute() {
            normalize_path(&target)
        } else {
            match current.parent() {
                Some(dir) => normalize_path(&dir.join(target)),
                None => normalize_path(&target),
            }
        };
        hops.push(current.clone());
    }
    hops
}

/// Canonicalize the parent directory while preserving the final symlink entry
/// name, so symlinked PATH/HOME directories deduplicate to the same entry.
fn resolve_entry(path: &Path) -> PathBuf {
    let normalized = normalize_path(path);
    match (normalized.parent(), normalized.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            std::fs::canonicalize(parent)
                .unwrap_or_else(|_| parent.to_path_buf())
                .join(name)
        }
        _ => normalized,
    }
}

/// Lexically collapse `.` and `..` segments so relative symlink targets like
/// `/usr/local/bin/../Cellar/abylab/...` match their canonical prefix.
fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A copy another package manager owns: deleting the file would leave that
/// package manager's database lying (brew upgrade, nix-collect-garbage).
fn foreign_installer(path: &Path) -> bool {
    let normalized = normalize_path(path);
    let Some(path) = normalized.to_str() else {
        return false;
    };
    path.starts_with("/nix/store/")
        || path.starts_with("/opt/homebrew/")
        || path.starts_with("/homebrew/")
        || path.starts_with("/run/current-system/sw/")
        || path.contains("/Cellar/")
        || path.contains("/.linuxbrew/")
        || path.contains("/.nix-profile/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aby-uninstall-{tag}-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_bin(path: &Path, body: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// The plan finds the binary in a PATH directory, follows a symlink to its
    /// payload, and refuses a file that is no longer called abylab.
    #[cfg(unix)]
    #[test]
    fn scan_finds_path_hits_payloads_and_the_running_exe() {
        let root = scratch("scan");
        let payload = root.join("libexec/abylab");
        write_bin(&payload, b"binary payload");
        let shim = root.join("path-bin/abylab");
        std::fs::create_dir_all(shim.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&payload, &shim).unwrap();
        let renamed = root.join("renamed/abylab-dev");
        write_bin(&renamed, b"not ours");

        let plan = scan(&ScanInput {
            current_exe: Some(renamed),
            dirs: vec![root.join("path-bin"), root.join("empty")],
            cargo_bin: None,
        });
        assert_eq!(
            plan.bins
                .iter()
                .map(|bin| bin.path.clone())
                .collect::<Vec<_>>(),
            vec![payload.clone(), shim.clone()],
            "the shim and its payload are both planned, sorted by path: {plan:?}"
        );
        assert!(plan.kept.is_empty());
        // The symlink counts as the link itself, the payload as its bytes.
        assert_eq!(
            plan.bytes(),
            std::fs::symlink_metadata(&shim).unwrap().len() + 14
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// cargo's bin is marked for `cargo uninstall`; another installer's copy is
    /// reported as kept and never queued.
    #[test]
    fn scan_separates_cargo_copies_and_foreign_installers() {
        let root = scratch("cargo");
        let cargo = root.join(".cargo/bin/abylab");
        write_bin(&cargo, b"cargo copy");
        let plan = scan(&ScanInput {
            current_exe: Some(cargo.clone()),
            dirs: vec![],
            cargo_bin: Some(root.join(".cargo/bin")),
        });
        assert_eq!(plan.bins.len(), 1);
        assert!(plan.bins[0].cargo, "{plan:?}");

        // Foreign paths are recognized by shape, and reported not planned.
        for path in [
            "/opt/homebrew/bin/abylab",
            "/usr/local/Cellar/abylab/0.1.12/bin/abylab",
            "/usr/local/bin/../Cellar/abylab/0.1.12/bin/abylab",
            "/home/linuxbrew/.linuxbrew/bin/abylab",
            "/home/linuxbrew/.linuxbrew/Cellar/abylab/0.1.12/bin/abylab",
            "/nix/store/abc-abylab/bin/abylab",
            "/run/current-system/sw/bin/abylab",
            "/Users/alice/.nix-profile/bin/abylab",
        ] {
            assert!(
                foreign_installer(Path::new(path)),
                "{path} is another installer's"
            );
        }
        assert!(!foreign_installer(Path::new(
            "/home/alice/.local/bin/abylab"
        )));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn scan_keeps_path_symlink_pointing_into_foreign_installer_cellar() {
        let root = scratch("foreign-link");
        let cellar_bin = root.join("Cellar/abylab/0.1.30/bin/abylab");
        write_bin(&cellar_bin, b"brew binary");
        let link = root.join("bin/abylab");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        // Relative symlink using `..`, mirroring Intel Homebrew `/usr/local/bin/abylab`.
        std::os::unix::fs::symlink("../Cellar/abylab/0.1.30/bin/abylab", &link).unwrap();

        let plan = scan(&ScanInput {
            current_exe: None,
            dirs: vec![root.join("bin")],
            cargo_bin: None,
        });
        assert!(
            plan.bins.is_empty(),
            "foreign installer symlink must not be planned for deletion: {plan:?}"
        );
        assert_eq!(plan.kept.len(), 1);
        assert_eq!(plan.kept[0].path, link);
        assert_eq!(plan.kept[0].why, ProgramKeepWhy::ForeignInstaller);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A wipe removes what the plan listed, leaves everything else (including
    /// the directory the binary lived in and a hand-edited startup file), and
    /// a second wipe is a no-op.
    #[cfg(unix)]
    #[test]
    fn a_wipe_removes_what_the_plan_listed_and_leaves_the_rest() {
        let root = scratch("wipe");
        let bin_dir = root.join("local/bin");
        write_bin(&bin_dir.join("abylab"), b"binary payload");
        let decoy = bin_dir.join("abylab.rb");
        write_bin(&decoy, b"not ours");
        let rc = root.join(".zshrc");
        std::fs::write(
            &rc,
            "# added by the abylab installer\n\
             export PATH=\"/home/alice/.local/bin:$PATH\"\n\
             set -gx EDITOR vim\n",
        )
        .unwrap();

        let plan = scan(&ScanInput {
            current_exe: None,
            dirs: vec![bin_dir.clone()],
            cargo_bin: None,
        });
        let outcome = wipe(&plan);
        assert_eq!(outcome.removed, 1);
        assert!(!outcome.cargo_uninstalled && !outcome.cargo_failed);
        assert_eq!(outcome.bytes, plan.bytes());
        assert!(outcome.failures.is_empty(), "{outcome:?}");
        assert!(!bin_dir.join("abylab").exists());
        assert!(decoy.exists(), "another file in the directory stays");
        assert!(bin_dir.exists(), "the directory itself stays");
        assert_eq!(
            std::fs::read_to_string(&rc).unwrap(),
            "# added by the abylab installer\n\
             export PATH=\"/home/alice/.local/bin:$PATH\"\n\
             set -gx EDITOR vim\n",
            "a shell startup file is never touched"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn scan_skips_directories_and_includes_intermediate_symlink_hops() {
        let root = scratch("hops-and-dirs");
        // Directory named `abylab` must be skipped, not planned as a binary.
        let dir_named_bin = root.join("dir-hit/abylab");
        std::fs::create_dir_all(&dir_named_bin).unwrap();

        // 2-hop chain: A -> B -> C (all named abylab).
        let payload = root.join("v2/abylab");
        write_bin(&payload, b"payload");
        let mid = root.join("current/abylab");
        std::fs::create_dir_all(mid.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&payload, &mid).unwrap();
        let entry = root.join("bin/abylab");
        std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&mid, &entry).unwrap();

        let plan = scan(&ScanInput {
            current_exe: None,
            dirs: vec![root.join("dir-hit"), root.join("bin")],
            cargo_bin: None,
        });
        let paths: Vec<PathBuf> = plan.bins.iter().map(|b| b.path.clone()).collect();
        assert!(!paths.contains(&dir_named_bin), "directory must be skipped");
        assert!(paths.contains(&entry), "top symlink planned");
        assert!(paths.contains(&mid), "intermediate hop planned");
        assert!(paths.contains(&payload), "final payload planned");
        let _ = std::fs::remove_dir_all(&root);
    }
}
