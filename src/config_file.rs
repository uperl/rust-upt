//! Changing the config file.
//!
//! Several `upt` can do that at the same time, and others read it meanwhile, without a lock.
//! So there is always a complete file in place: a new one [replaces](replace) it at once. Who
//! wants to change it takes a [lock](lock) first, which is on a file of its own next to it,
//! `config.toml.lock`. That is never removed, since somebody else can be waiting for it, and
//! the lock on another file by that name would be another lock.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::config::DEFAULT_FILE;

/// Replace the text of the config file at `path` with what `edit` makes of it. If there is
/// none, that starts with the starter template, so that comments and unrelated sections are
/// preserved either way. If it `must_exist`, because it is one that was asked for, that is an
/// error instead, and nothing is made. If `edit` fails, nothing is changed.
pub fn edit(
    path: &Path,
    must_exist: bool,
    edit: impl FnOnce(&str) -> Result<String>,
) -> Result<()> {
    let path = resolve(path)?;
    // This is so as to not leave a lock, or a directory for it. It counts what there is once
    // there is one.
    read(&path, must_exist)?;
    let _lock = lock(&path)?;
    let edited = edit(&read(&path, must_exist)?)?;
    replace(&path, &edited)
}

/// Write the starter template to `path`, unless there is something by now.
pub fn create_default(path: &Path) -> Result<()> {
    let path = resolve(path)?;
    // There nearly always is, and then this takes no lock.
    if path.exists() {
        return Ok(());
    }
    let _lock = lock(&path)?;
    match path.exists() {
        true => Ok(()),
        false => replace(&path, DEFAULT_FILE),
    }
}

/// The text of the config file. If there is none, that is the starter template, or an error if
/// it `must_exist`.
pub fn read(path: &Path, must_exist: bool) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == ErrorKind::NotFound && must_exist => {
            bail!("the config file {} is not there anymore", path.display())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(DEFAULT_FILE.to_string()),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// The file that `path` leads to, if it is a symbolic link, whether or not there is one. The
/// link is not to be replaced, and all that lead there have to take the same lock.
fn resolve(path: &Path) -> Result<PathBuf> {
    let mut path = std::path::absolute(path)
        .with_context(|| format!("invalid path of a config file {}", path.display()))?;
    for _ in 0..40 {
        let Ok(target) = fs::read_link(&path) else {
            // It can still be in a directory that is a link.
            let parent = path.parent().and_then(|dir| fs::canonicalize(dir).ok());
            return Ok(match (parent, path.file_name()) {
                (Some(parent), Some(name)) => parent.join(name),
                _ => path,
            });
        };
        path = path.parent().unwrap_or(Path::new("")).join(target);
    }
    bail!("{} is a symbolic link that leads nowhere", path.display())
}

/// `path` with `end` after its name.
fn beside(path: &Path, end: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(end);
    PathBuf::from(name)
}

/// Keep others from changing the config file at `path` until the result is dropped.
fn lock(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let path = beside(path, ".lock");
    let locking = || format!("locking {}", path.display());
    let mut options = OpenOptions::new();
    let options = options.create(true).truncate(false).write(true);
    let file = options.open(&path).with_context(locking)?;
    file.lock().with_context(locking)?;
    Ok(file)
}

/// Make a new file next to `path` that nothing else is called like, whatever else is there.
fn create_beside(path: &Path) -> std::io::Result<(File, PathBuf)> {
    let mut attempt = 0;
    loop {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.unwrap_or_default().as_nanos();
        let new = beside(path, &format!(".upt-{}-{now}.tmp", std::process::id()));
        match File::create_new(&new) {
            Ok(file) => return Ok((file, new)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists && attempt < 100 => attempt += 1,
            Err(err) => return Err(err),
        }
    }
}

/// Have a file with this `text` at `path`, instead of the one that is there, if any. Who reads
/// that finds either all of the old one or all of the new one. This takes the [lock].
fn replace(path: &Path, text: &str) -> Result<()> {
    let writing = || format!("writing {}", path.display());
    let (mut file, new) = create_beside(path).with_context(writing)?;
    let write = || -> std::io::Result<()> {
        match fs::metadata(path) {
            Ok(old) => file.set_permissions(old.permissions())?,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&new, path)
    };
    write()
        .inspect_err(|_| {
            // It is the one that was made above.
            let _ = fs::remove_file(&new);
        })
        .with_context(writing)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::config::Config;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let name = format!("upt-config-{tag}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(fs::canonicalize(dir).unwrap())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn who_reads_it_always_finds_all_of_it() {
        let tmp = TempDir::new("readers");
        let path = tmp.0.join("config.toml");
        let is_done = AtomicBool::new(false);
        create_default(&path).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while !is_done.load(Ordering::Relaxed) {
                        let text = fs::read_to_string(&path).unwrap();
                        assert!(text.starts_with(DEFAULT_FILE), "{}", text.len());
                        Config::load(&path).unwrap();
                    }
                });
            }
            // It gets longer and shorter.
            for n in 0..200 {
                let more = "# more\n".repeat(n % 7 * 500);
                edit(&path, false, |_| Ok(format!("{DEFAULT_FILE}{more}"))).unwrap();
            }
            is_done.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn one_that_was_asked_for_is_not_made_again() {
        let tmp = TempDir::new("explicit");
        let path = tmp.0.join("config.toml");
        let append = |text: &str| Ok(format!("{text}# more\n"));
        for path in [&path, &tmp.0.join("none/config.toml")] {
            let err = edit(path, true, append).unwrap_err().to_string();
            assert!(err.ends_with("config.toml is not there anymore"), "{err}");
        }
        // Not even a lock.
        assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), 0);

        fs::write(&path, "a = 1\n").unwrap();
        edit(&path, true, append).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a = 1\n# more\n");

        // It can also go while this waits for the lock.
        let held = lock(&path).unwrap();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| edit(&path, true, append));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!waiting.is_finished());
            fs::remove_file(&path).unwrap();
            drop(held);
            assert!(waiting.join().unwrap().is_err());
        });
        assert!(!path.exists());
    }

    #[test]
    fn a_failed_edit_changes_nothing() {
        let tmp = TempDir::new("failed");
        let path = tmp.0.join("sub/config.toml");
        let fails = |text: &str| -> Result<String> { bail!("{} bytes", text.len()) };
        let err = edit(&path, false, fails).unwrap_err().to_string();
        assert_eq!(err, format!("{} bytes", DEFAULT_FILE.len()));
        assert!(!path.exists());
        edit(&path, false, |_| Ok("a = 1\n".to_string())).unwrap();
        edit(&path, false, fails).unwrap_err();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a = 1\n");
        // What there is, is not replaced with the template either.
        create_default(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a = 1\n");
        let mut names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["config.toml", "config.toml.lock"]);
    }

    /// Whatever they are called, they can be of the user or of another program.
    #[test]
    fn other_files_next_to_it_are_left_alone() {
        let tmp = TempDir::new("others");
        let path = tmp.0.join("config.toml");
        let others = ["new", "lock", "tmp", "bak", "upt-1-1.tmp"];
        let others = others.map(|end| tmp.0.join(format!("config.toml.{end}")));
        for other in &others {
            fs::write(other, format!("mine: {}", other.display())).unwrap();
        }
        let unchanged = |expected: usize| {
            for other in &others {
                let text = fs::read_to_string(other).unwrap();
                assert_eq!(text, format!("mine: {}", other.display()));
            }
            // Nor is anything of ours left.
            assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), expected);
        };
        edit(&path, false, |_| bail!("no")).unwrap_err();
        unchanged(others.len());
        create_default(&path).unwrap();
        unchanged(others.len() + 1);
        edit(&path, false, |_| Ok("a = 1\n".to_string())).unwrap();
        unchanged(others.len() + 1);
        edit(&path, false, |_| bail!("no")).unwrap_err();
        unchanged(others.len() + 1);
        // This one only fails at the end.
        let dir = tmp.0.join("dir");
        fs::create_dir_all(dir.join("x")).unwrap();
        replace(&dir, "text").unwrap_err();
        unchanged(others.len() + 2);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a = 1\n");
    }

    #[cfg(unix)]
    #[test]
    fn links_and_permissions_stay_as_they_are() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = TempDir::new("links");
        let real = tmp.0.join("dotfiles/upt.toml");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        // One of them leads there by another link, and the file is yet to be made.
        let (link, other) = (tmp.0.join("link"), tmp.0.join("other"));
        symlink("dotfiles/upt.toml", &link).unwrap();
        symlink(&link, &other).unwrap();
        assert_eq!(resolve(&link).unwrap(), real);
        assert_eq!(resolve(&other).unwrap(), real);
        create_default(&other).unwrap();
        assert_eq!(fs::read_to_string(&real).unwrap(), DEFAULT_FILE);
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        edit(&link, false, |text| Ok(format!("{text}# mine\n"))).unwrap();
        assert!(fs::read_to_string(&real).unwrap().ends_with("# mine\n"));
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        symlink("loop", tmp.0.join("loop")).unwrap();
        assert!(edit(&tmp.0.join("loop"), false, |text| Ok(text.to_string())).is_err());
    }
}
