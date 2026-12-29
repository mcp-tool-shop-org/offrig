//! Small file helpers shared by the modules that edit user files.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::error::{Error, Result};

/// The bytes of a new `.offrig/.gitignore`. `*` makes the directory ignore itself.
const OFFRIG_GITIGNORE: &[u8] = b"*\n";

/// Write `.offrig/.gitignore` when `dir` is that directory, or sits inside it.
///
/// An existing file is left byte-for-byte, including a file that is not `*`.
/// This does not create `.offrig` and does not touch the project's own
/// `.gitignore`. A path that is not under `.offrig` is left alone.
pub fn ensure_offrig_ignore(dir: &Path) -> Result<()> {
    let Some(root) = dir
        .ancestors()
        .find(|path| path.file_name() == Some(OsStr::new(".offrig")))
    else {
        return Ok(());
    };
    if !root.is_dir() {
        return Ok(());
    }
    let path = root.join(".gitignore");
    if path.exists() {
        return Ok(());
    }
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(Error::io("writing .offrig/.gitignore", e)),
    };
    if let Err(e) = file.write_all(OFFRIG_GITIGNORE) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(Error::io("writing .offrig/.gitignore", e));
    }
    Ok(())
}

/// Write via a sibling temp file and a rename, so a crash never leaves half a file.
/// Bytes are written as given (no BOM is added).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    }
    let tmp = path.with_extension("offrig-tmp");
    std::fs::write(&tmp, bytes).map_err(|e| Error::io(format!("writing {}", tmp.display()), e))?;
    std::fs::rename(&tmp, path).map_err(|e| Error::io(format!("replacing {}", path.display()), e))
}

/// A lock file that is removed when this drops.
pub struct LockGuard(PathBuf);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Take the lock file `<dir>/<name>` (created with `create_new`, so exactly one holder),
/// waiting up to `wait`. A lock older than `stale` belongs to a holder that died and is
/// broken. `what` names the lock in the timeout message.
pub fn lock_file(
    dir: &Path,
    name: &str,
    wait: Duration,
    stale: Duration,
    what: &str,
) -> Result<LockGuard> {
    std::fs::create_dir_all(dir)
        .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
    let path = dir.join(name);
    let deadline = Instant::now() + wait;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(LockGuard(path)),
            // On Windows a lock that is being deleted answers PermissionDenied.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                // A holder that died must not wedge every other.
                let age = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok());
                if age.is_some_and(|a| a > stale) {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(Error::Timeout(format!("{what} {}", path.display())));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(Error::io(format!("locking {}", path.display()), e)),
        }
    }
}

/// Copy `path` to `<path>.offrig.bak` before offrig first changes it, and keep that
/// first copy: it is the state to restore if offrig is removed.
pub fn backup_once(path: &Path) -> Result<Option<PathBuf>> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".offrig.bak");
    let bak = PathBuf::from(name);
    if !bak.exists() {
        std::fs::copy(path, &bak)
            .map_err(|e| Error::io(format!("backing up {}", path.display()), e))?;
    }
    Ok(Some(bak))
}

/// Tests point the binaries at a temp home so nothing touches the real `~/.ssh` or
/// Zed settings. Debug builds only: a release binary ignores it, like the mock RunPod.
#[cfg(debug_assertions)]
pub fn test_home() -> Option<PathBuf> {
    std::env::var_os("OFFRIG_TEST_HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

#[cfg(not(debug_assertions))]
pub fn test_home() -> Option<PathBuf> {
    None
}

pub fn home_ssh_dir() -> Result<PathBuf> {
    if let Some(h) = test_home() {
        return Ok(h.join(".ssh"));
    }
    dirs::home_dir()
        .map(|h| h.join(".ssh"))
        .ok_or_else(|| Error::Config("no home directory".into()))
}

/// Remove a Windows verbatim path prefix (`\\?\` or `\\?\UNC\`) so paths stay
/// compatible with child processes such as `scp` and display cleanly.
#[cfg(any(windows, test))]
fn strip_verbatim_prefix_str(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    }
}

#[cfg(windows)]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    PathBuf::from(strip_verbatim_prefix_str(&path.to_string_lossy()))
}

#[cfg(not(windows))]
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    path
}

/// Resolve `requested` strictly inside `root` using canonical path containment.
///
/// Relative paths are resolved against `root`. For targets that do not exist yet
/// (e.g. download destinations or saved log files), the nearest existing ancestor
/// directory is canonicalized and verified to stay inside canonical `root` without
/// creating any directories. Rejects `..` traversal, absolute paths outside `root`,
/// Windows drive-relative paths, broken symlinks, symlink escapes, control
/// characters, and the project root itself.
pub fn confine_to_root(root: &Path, requested: &Path) -> Result<PathBuf> {
    if requested.as_os_str().is_empty() {
        return Err(Error::Refused("local path must not be empty".into()));
    }
    let mut has_prefix = false;
    for comp in requested.components() {
        match comp {
            Component::ParentDir => {
                return Err(Error::Refused(format!(
                    "{} must not contain '..'; paths must stay inside the project directory",
                    requested.display()
                )));
            }
            Component::Prefix(_) => {
                has_prefix = true;
            }
            Component::Normal(seg) => {
                if seg
                    .to_string_lossy()
                    .chars()
                    .any(|c| matches!(c, '\0' | '\r' | '\n'))
                {
                    return Err(Error::Refused(format!(
                        "{} contains invalid control characters",
                        requested.display()
                    )));
                }
            }
            Component::RootDir | Component::CurDir => {}
        }
    }
    if has_prefix && !requested.is_absolute() {
        return Err(Error::Refused(format!(
            "{} must be a plain relative path or full path inside the project directory",
            requested.display()
        )));
    }
    let canon_root = std::fs::canonicalize(root)
        .map_err(|e| Error::io(format!("resolving project root {}", root.display()), e))?;
    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        root.join(requested)
    };
    let mut tail: Vec<OsString> = Vec::new();
    let mut probe = candidate.as_path();
    let canon_ancestor = loop {
        match std::fs::canonicalize(probe) {
            Ok(c) => break c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(probe).is_ok() {
                    return Err(Error::Refused(format!(
                        "{} is a broken symlink and cannot be resolved inside the project directory",
                        requested.display()
                    )));
                }
                let Some(name) = probe.file_name() else {
                    return Err(Error::Refused(format!(
                        "{} is outside the project directory",
                        requested.display()
                    )));
                };
                tail.push(name.to_os_string());
                let Some(parent) = probe.parent() else {
                    return Err(Error::Refused(format!(
                        "{} is outside the project directory",
                        requested.display()
                    )));
                };
                probe = parent;
            }
            Err(e) => {
                return Err(Error::io(format!("resolving {}", requested.display()), e));
            }
        }
    };
    if !canon_ancestor.starts_with(&canon_root) {
        return Err(Error::Refused(format!(
            "{} is outside the project directory",
            requested.display()
        )));
    }
    let mut resolved = canon_ancestor;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    if resolved == canon_root {
        return Err(Error::Refused(format!(
            "{} must name a file or subdirectory inside the project directory, not the project root itself",
            requested.display()
        )));
    }
    Ok(strip_verbatim_prefix(resolved))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("offrig-fsutil-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("temp dir");
        d
    }

    #[test]
    fn write_atomic_creates_parents_replaces_and_leaves_no_temp_file() {
        let dir = temp("atomic");
        let target = dir.join("a").join("b").join("settings.json");
        write_atomic(&target, b"first").expect("create with parents");
        assert_eq!(std::fs::read(&target).expect("read"), b"first");
        write_atomic(&target, b"\xEF\xBB\xBFsecond").expect("replace");
        assert_eq!(
            std::fs::read(&target).expect("read"),
            b"\xEF\xBB\xBFsecond",
            "bytes are written as given"
        );
        assert!(!target.with_extension("offrig-tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_reports_where_it_failed() {
        let dir = temp("atomic-fail");
        // A file where a directory is needed.
        let blocker = dir.join("file");
        std::fs::write(&blocker, b"x").expect("write");
        let err = write_atomic(&blocker.join("child").join("f"), b"y").expect_err("no dir");
        assert!(matches!(err, Error::Io { .. }), "{err}");
        assert!(err.to_string().contains("creating"), "{err}");
        // A directory where the file should go: the rename cannot replace it.
        let as_dir = dir.join("occupied");
        std::fs::create_dir_all(&as_dir).expect("dir");
        let err = write_atomic(&as_dir, b"y").expect_err("target is a directory");
        assert!(matches!(err, Error::Io { .. }), "{err}");
        assert!(as_dir.is_dir(), "the original directory is untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_once_keeps_the_first_copy_only() {
        let dir = temp("backup");
        let f = dir.join("config");
        assert_eq!(
            backup_once(&f).expect("missing"),
            None,
            "nothing to back up"
        );
        std::fs::write(&f, b"original").expect("write");
        let bak = backup_once(&f).expect("first").expect("a backup path");
        assert!(bak.to_string_lossy().ends_with("config.offrig.bak"));
        assert_eq!(std::fs::read(&bak).expect("read"), b"original");
        std::fs::write(&f, b"edited").expect("write");
        assert_eq!(backup_once(&f).expect("second"), Some(bak.clone()));
        assert_eq!(
            std::fs::read(&bak).expect("read"),
            b"original",
            "the first copy is the one to restore"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_verbatim_prefix_handles_drive_unc_and_plain_paths() {
        assert_eq!(
            strip_verbatim_prefix_str(r"\\?\C:\AI\project\out.bin"),
            r"C:\AI\project\out.bin"
        );
        assert_eq!(
            strip_verbatim_prefix_str(r"\\?\UNC\server\share\out.bin"),
            r"\\server\share\out.bin"
        );
        assert_eq!(
            strip_verbatim_prefix_str("/tmp/project/out.bin"),
            "/tmp/project/out.bin"
        );
    }

    #[test]
    fn confine_to_root_allows_nested_project_paths_and_blocks_escapes() {
        let base = temp("confine");
        let root = base.join("proj");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("sub")).expect("root");
        std::fs::create_dir_all(&outside).expect("outside");
        let inside_file = root.join("sub").join("data.txt");
        let outside_file = outside.join("secret.txt");
        std::fs::write(&inside_file, b"ok").expect("inside");
        std::fs::write(&outside_file, b"secret").expect("outside");

        // Existing relative & absolute paths inside project pass.
        let p = confine_to_root(&root, Path::new("sub/data.txt")).expect("rel existing");
        assert!(p.ends_with(Path::new("sub").join("data.txt")));
        let p_abs = confine_to_root(&root, &inside_file).expect("abs existing");
        assert_eq!(p, p_abs);

        // Not-yet-existing nested paths inside project pass without creating directories.
        let nested =
            confine_to_root(&root, Path::new("out/logs/train.log")).expect("nested non-existent");
        assert!(nested.ends_with(Path::new("out").join("logs").join("train.log")));
        assert!(!root.join("out").exists(), "must not create directories");
        let nested_abs =
            confine_to_root(&root, &root.join("results").join("out.bin")).expect("abs nested");
        assert!(nested_abs.ends_with(Path::new("results").join("out.bin")));

        // Traversal, outside absolute paths (existing & non-existent), empty, root, and control chars are refused.
        for bad in [
            Path::new(""),
            Path::new("."),
            root.as_path(),
            Path::new("../outside/secret.txt"),
            Path::new("sub/../../outside/secret.txt"),
            Path::new("sub/../data.txt"),
            outside_file.as_path(),
            &outside.join("new/file.log"),
            Path::new("bad\nname.txt"),
            Path::new("bad\rname.txt"),
        ] {
            let err = confine_to_root(&root, bad).expect_err(&format!("must refuse {bad:?}"));
            assert!(matches!(err, Error::Refused(_)), "{bad:?}: {err}");
        }

        // Missing project root fails with Io.
        let missing_root = base.join("no-such-root");
        assert!(matches!(
            confine_to_root(&missing_root, Path::new("a.txt")),
            Err(Error::Io { .. })
        ));

        #[cfg(windows)]
        {
            let err = confine_to_root(&root, Path::new("C:relative.txt"))
                .expect_err("drive-relative refused");
            assert!(matches!(err, Error::Refused(_)), "{err}");
        }

        // Symlink escapes (existing target, nested non-existent target under symlinked dir, broken symlink).
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside_file, root.join("link-file")).expect("symlink file");
            symlink(&outside, root.join("link-dir")).expect("symlink dir");
            symlink(outside.join("missing"), root.join("broken-link")).expect("broken symlink");
            symlink(&inside_file, root.join("ok-link")).expect("internal symlink");

            assert!(confine_to_root(&root, Path::new("ok-link")).is_ok());
            for escape in [
                "link-file",
                "link-dir/secret.txt",
                "link-dir/new/nested.log",
                "broken-link",
                "broken-link/child.log",
            ] {
                let err = confine_to_root(&root, Path::new(escape))
                    .expect_err(&format!("symlink escape {escape} must fail"));
                assert!(matches!(err, Error::Refused(_)), "{escape}: {err}");
            }
        }
        #[cfg(windows)]
        {
            // Directory junctions work on Windows without elevated privileges.
            let link_dir = root.join("link-dir");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_dir)
                .arg(&outside)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                for escape in ["link-dir/secret.txt", "link-dir/new/nested.log"] {
                    let err = confine_to_root(&root, Path::new(escape))
                        .expect_err(&format!("junction escape {escape} must fail"));
                    assert!(matches!(err, Error::Refused(_)), "{escape}: {err}");
                }
                let _ = std::fs::remove_dir(&link_dir);
            }
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
