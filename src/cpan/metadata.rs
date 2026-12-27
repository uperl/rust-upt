//! Reading the metadata of a distribution when it may not have any.
//!
//! `cpan-distribution-build` does this for one that it opens. This has the same
//! rules, for a directory with nothing to configure, and for the optional `MYMETA`.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, bail};
use cpan_distribution_meta::Meta;

/// What a distribution comes with, in the order they are looked for.
pub(super) const META: [&str; 2] = ["META.json", "META.yml"];

/// What configuring it writes.
pub(super) const MYMETA: [&str; 2] = ["MYMETA.json", "MYMETA.yml"];

/// The metadata in the first of the files `names` that is in `dir`, or `None` if there
/// are none. One that is there but not valid is an error, and does not count as missing.
pub(super) fn read(dir: &Path, names: [&str; 2]) -> Result<Option<Meta>> {
    for path in names.map(|name| dir.join(name)) {
        let reading = || format!("reading {}", path.display());
        // This does not follow a link, so it finds a broken one.
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            found => found.with_context(reading)?,
        };
        // Reading a pipe, for one, may never end.
        if !fs::metadata(&path).with_context(reading)?.is_file() {
            bail!("{} is not a file", path.display());
        }
        return cpan_distribution_meta::from_path(&path)
            .map(Some)
            .with_context(reading);
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const JSON: &str = r#"{"name":"Foo-Json","version":"1.0","meta-spec":{"version":2}}"#;
    const YML: &str = "---\nname: Foo-Yml\nversion: '1.0'\nmeta-spec:\n  version: 1.4\n";

    /// An empty directory, for as long as this is there.
    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Self {
            let name = format!("upt-metadata-{tag}-{}", std::process::id());
            let dir = Dir(std::env::temp_dir().join(name));
            fs::create_dir_all(&dir.0).unwrap();
            dir
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn name(dir: &Path) -> Option<String> {
        read(dir, META).unwrap().map(|meta| meta.name)
    }

    #[test]
    fn json_is_first_and_neither_is_fine() {
        let tmp = Dir::new("order");
        let dir = tmp.path();
        assert_eq!(name(dir), None);
        fs::write(dir.join("META.yml"), YML).unwrap();
        assert_eq!(name(dir).as_deref(), Some("Foo-Yml"));
        fs::write(dir.join("META.json"), JSON).unwrap();
        assert_eq!(name(dir).as_deref(), Some("Foo-Json"));
        assert!(read(dir, MYMETA).unwrap().is_none());
    }

    #[test]
    fn an_invalid_one_is_not_the_same_as_none() {
        let tmp = Dir::new("invalid");
        let json = tmp.path().join("META.json");
        fs::write(tmp.path().join("META.yml"), YML).unwrap();
        let fails = || {
            let err = format!("{:#}", read(tmp.path(), META).unwrap_err());
            assert!(err.contains("META.json"), "{err}");
        };
        fs::write(&json, "{ not json").unwrap();
        fails();
        fs::remove_file(&json).unwrap();
        fs::create_dir(&json).unwrap();
        fails();
    }

    #[cfg(unix)]
    #[test]
    fn links_are_followed_unless_broken() {
        let tmp = Dir::new("links");
        fs::write(tmp.path().join("META.yml"), YML).unwrap();
        std::os::unix::fs::symlink("real", tmp.path().join("META.json")).unwrap();
        let err = format!("{:#}", read(tmp.path(), META).unwrap_err());
        assert!(err.contains("META.json"), "{err}");
        fs::write(tmp.path().join("real"), JSON).unwrap();
        assert_eq!(name(tmp.path()).as_deref(), Some("Foo-Json"));
    }
}
