//! Replacing several files of a mirror, so that a replacement that does not get to its end
//! can be undone.
//!
//! There is a journal of what is to be replaced, with the files that were there, until it
//! is done. If something fails, everything is put back. If the run itself is interrupted,
//! the next one finds the journal, and does that.
//!
//! This is recoverable, but not atomic. Each file is replaced at once, but one after the
//! other, and the clients that read the mirror know nothing of the journal or the lock. So
//! they can find new `CHECKSUMS` with the old index:
//!
//! * for a moment, while a run replaces them;
//! * after a run was interrupted while doing that, until another one has recovered.
//!
//! What they can run into then is an archive of the old index that the new `CHECKSUMS` do
//! not have, which `cpanm --verify` refuses. The other way around does not happen: the
//! index is replaced last and put back first, so a new one always has its `CHECKSUMS`.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{INDEX, STATE_DIR, check_path, create_dir_all, rename, write_synced};

/// What is to be replaced, in this order.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    files: Vec<Entry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// Relative to the mirror's directory, and always with `/`.
    path: String,
    /// Whether there was one, and so a copy to put back.
    existed: bool,
}

fn work_dir(directory: &Path) -> PathBuf {
    directory.join(STATE_DIR).join("publishing")
}

fn journal_path(directory: &Path) -> PathBuf {
    work_dir(directory).join("journal.json")
}

/// The file that was in place of number `n` in the journal.
fn old_path(directory: &Path, n: usize) -> PathBuf {
    work_dir(directory).join(format!("old-{n}"))
}

/// Whether the file that was in place of number `n` is yet to be put back.
fn is_kept(directory: &Path, n: usize) -> Result<bool> {
    let old = old_path(directory, n);
    match fs::symlink_metadata(&old) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("reading {}", old.display())),
    }
}

/// Put `files` in place: each is a path relative to the mirror in `directory`, and the
/// file that is to be there. If this fails, what was replaced is put back.
pub(super) fn publish(directory: &Path, files: &[(String, PathBuf)]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    prepare(directory, files)?;
    let replace = || -> Result<()> {
        for (path, new) in files {
            let file = directory.join(path);
            create_dir_all(file.parent().unwrap())?;
            rename(new, &file)?;
        }
        // From here on, it is done.
        let journal = journal_path(directory);
        fs::remove_file(&journal).with_context(|| format!("removing {}", journal.display()))
    };
    if let Err(err) = replace() {
        return Err(match recover(directory) {
            Ok(_) => err.context("the mirror was left as it was"),
            Err(again) => err.context(format!(
                "the mirror could not be put back as it was, which the next run will try \
                 again: {again:#}"
            )),
        });
    }
    let _ = fs::remove_dir_all(work_dir(directory));
    Ok(())
}

/// Keep what is there now, and then write the journal.
fn prepare(directory: &Path, files: &[(String, PathBuf)]) -> Result<()> {
    let work = work_dir(directory);
    remove_dir_all(&work)?;
    create_dir_all(&work)?;
    let mut entries = Vec::new();
    for (n, (path, _)) in files.iter().enumerate() {
        let file = directory.join(path);
        let old = old_path(directory, n);
        // Not every file system has hard links.
        let kept = fs::hard_link(&file, &old).or_else(|_| fs::copy(&file, &old).map(drop));
        let existed = match kept {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::NotFound => false,
            Err(err) => {
                let _ = fs::remove_dir_all(&work);
                return Err(err).with_context(|| format!("keeping {}", file.display()));
            }
        };
        entries.push(Entry {
            path: path.clone(),
            existed,
        });
    }
    // It is only there once it is complete.
    let new = work.join("journal.new");
    let journal = Journal { files: entries };
    write_synced(&new, &serde_json::to_vec(&journal)?)?;
    rename(&new, &journal_path(directory))
}

/// If there is a journal, put everything back as it was. Returns whether there was one.
/// This can itself be interrupted, and done again.
pub(super) fn recover(directory: &Path) -> Result<bool> {
    let Some(journal) = load(directory)? else {
        remove_dir_all(&work_dir(directory))?;
        return Ok(false);
    };
    for (n, entry) in journal.files.iter().enumerate().rev() {
        let file = directory.join(&entry.path);
        let result = if !entry.existed {
            match fs::remove_file(&file) {
                // Removed already, or never put there.
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
                result => result,
            }
        } else if is_kept(directory, n)? {
            // `NotFound` is a failure here: the old file is there, so it is the
            // directory for it that is not.
            fs::create_dir_all(file.parent().unwrap())
                .and_then(|()| fs::rename(old_path(directory, n), &file))
        } else {
            // Put back already.
            Ok(())
        };
        // The journal, and the old files that are left, stay for another try.
        result.with_context(|| format!("putting back {}", file.display()))?;
    }
    remove_dir_all(&work_dir(directory))?;
    Ok(true)
}

/// The index of the mirror in `directory`, or what it is once that is recovered.
pub(super) fn index(directory: &Path) -> Result<Vec<u8>> {
    let mut path = directory.join(INDEX);
    if let Some(journal) = load(directory)?
        && let Some(n) = journal.files.iter().position(|entry| entry.path == INDEX)
    {
        // Without that, it was put back already, unless there was none.
        if is_kept(directory, n)? || !journal.files[n].existed {
            path = old_path(directory, n);
        }
    }
    fs::read(&path).with_context(|| format!("there is no mirror: reading {}", path.display()))
}

fn load(directory: &Path) -> Result<Option<Journal>> {
    let path = journal_path(directory);
    let text = match fs::read(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let journal: Journal =
        serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))?;
    for entry in &journal.files {
        check_path(&entry.path).with_context(|| format!("in {}", path.display()))?;
    }
    Ok(Some(journal))
}

fn remove_dir_all(dir: &Path) -> Result<()> {
    let result: io::Result<()> = fs::remove_dir_all(dir);
    match result {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("removing {}", dir.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::TempDir;
    use super::*;

    const SUMS: &str = "authors/id/A/AC/ACME/CHECKSUMS";
    const NEW: &str = "authors/id/B/BO/BOB/CHECKSUMS";

    /// A mirror with an index and `SUMS`, and new files for these and `NEW`.
    fn mirror(tag: &str) -> (TempDir, Vec<(String, PathBuf)>) {
        let tmp = TempDir::new(tag);
        for path in [SUMS, INDEX] {
            let file = tmp.0.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "old").unwrap();
        }
        let files = [SUMS, NEW, INDEX].map(|path| {
            let new = tmp.0.join(path.replace('/', "-"));
            fs::write(&new, "new").unwrap();
            (path.to_string(), new)
        });
        (tmp, files.to_vec())
    }

    fn read(tmp: &TempDir) -> [Option<String>; 3] {
        [SUMS, NEW, INDEX].map(|path| fs::read_to_string(tmp.0.join(path)).ok())
    }

    fn all(text: &str, new: Option<&str>) -> [Option<String>; 3] {
        [Some(text), new, Some(text)].map(|text| text.map(str::to_string))
    }

    #[test]
    fn all_files_are_replaced() {
        let (tmp, files) = mirror("publish");
        publish(&tmp.0, &files).unwrap();
        assert_eq!(read(&tmp), all("new", Some("new")));
        assert!(!work_dir(&tmp.0).exists());
        assert!(!recover(&tmp.0).unwrap());
        assert_eq!(read(&tmp), all("new", Some("new")));
    }

    #[test]
    fn a_failure_puts_everything_back() {
        let (tmp, files) = mirror("publish-fail");
        // The last one cannot be put in place.
        fs::remove_file(&files[2].1).unwrap();
        let err = format!("{:#}", publish(&tmp.0, &files).unwrap_err());
        assert!(err.contains("left as it was"), "{err}");
        assert_eq!(read(&tmp), all("old", None));
        assert!(!work_dir(&tmp.0).exists());

        // Nor can one that is a directory now, before anything is replaced.
        let (tmp, files) = mirror("publish-dir");
        fs::create_dir_all(tmp.0.join(NEW)).unwrap();
        publish(&tmp.0, &files).unwrap_err();
        assert_eq!(read(&tmp), all("old", None));
        assert!(!work_dir(&tmp.0).exists());
    }

    /// Whenever the run that did it, and one that recovers from that, ended.
    #[test]
    fn an_interrupted_one_is_undone() {
        for replaced in 0..=3 {
            for recovered in 0..=3 {
                let (tmp, files) = mirror("publish-stop");
                prepare(&tmp.0, &files).unwrap();
                for (path, new) in &files[..replaced] {
                    let file = tmp.0.join(path);
                    fs::create_dir_all(file.parent().unwrap()).unwrap();
                    fs::rename(new, file).unwrap();
                }
                for n in (0..3).rev().take(recovered) {
                    let file = tmp.0.join(&files[n].0);
                    if files[n].0 == NEW {
                        let _ = fs::remove_file(file);
                    } else {
                        fs::rename(old_path(&tmp.0, n), file).unwrap();
                    }
                }
                assert_eq!(index(&tmp.0).unwrap(), b"old", "{replaced} {recovered}");
                assert!(recover(&tmp.0).unwrap());
                assert_eq!(read(&tmp), all("old", None), "{replaced} {recovered}");
                assert!(!work_dir(&tmp.0).exists());
            }
        }
    }

    /// The old file is there, but the directory to put it back in is not.
    #[test]
    fn a_missing_directory_does_not_lose_the_old_file() {
        let (tmp, files) = mirror("publish-parent");
        prepare(&tmp.0, &files).unwrap();
        let parent = tmp.0.join("authors/id/A/AC");
        fs::remove_dir_all(&parent).unwrap();
        assert!(recover(&tmp.0).unwrap());
        assert_eq!(read(&tmp), all("old", None));
        assert!(!work_dir(&tmp.0).exists());

        // If it cannot be made either, nothing is lost, and it can be tried again.
        let (tmp, files) = mirror("publish-no-parent");
        prepare(&tmp.0, &files).unwrap();
        let parent = tmp.0.join("authors/id/A/AC");
        fs::remove_dir_all(&parent).unwrap();
        fs::write(&parent, "in the way").unwrap();
        for _ in 0..2 {
            let err = format!("{:#}", recover(&tmp.0).unwrap_err());
            assert!(err.contains("putting back"), "{err}");
            assert!(journal_path(&tmp.0).exists());
            assert_eq!(fs::read(old_path(&tmp.0, 0)).unwrap(), b"old");
            assert_eq!(index(&tmp.0).unwrap(), b"old");
        }
        fs::remove_file(&parent).unwrap();
        assert!(recover(&tmp.0).unwrap());
        assert_eq!(read(&tmp), all("old", None));
        assert!(!work_dir(&tmp.0).exists());
    }

    #[test]
    fn what_was_only_being_prepared_is_forgotten() {
        let (tmp, files) = mirror("publish-early");
        prepare(&tmp.0, &files).unwrap();
        fs::remove_file(journal_path(&tmp.0)).unwrap();
        assert!(!recover(&tmp.0).unwrap());
        assert_eq!(read(&tmp), all("old", None));
        assert!(!work_dir(&tmp.0).exists());
    }

    #[test]
    fn there_is_no_index_if_the_first_was_never_published() {
        let (tmp, files) = mirror("publish-first");
        fs::remove_file(tmp.0.join(INDEX)).unwrap();
        prepare(&tmp.0, &files).unwrap();
        fs::rename(&files[2].1, tmp.0.join(INDEX)).unwrap();
        assert!(index(&tmp.0).is_err());
        assert!(recover(&tmp.0).unwrap());
        assert!(index(&tmp.0).is_err());
        assert!(!tmp.0.join(INDEX).exists());
    }

    #[test]
    fn a_journal_stays_in_the_mirror() {
        let (tmp, _) = mirror("publish-escape");
        let journal = r#"{"files":[{"path":"../x","existed":false}]}"#;
        fs::create_dir_all(work_dir(&tmp.0)).unwrap();
        fs::write(journal_path(&tmp.0), journal).unwrap();
        let err = format!("{:#}", recover(&tmp.0).unwrap_err());
        assert!(err.contains("unsafe"), "{err}");
    }
}
