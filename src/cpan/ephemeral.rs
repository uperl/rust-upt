//! A place for what is only needed to configure, build and test something:
//! `--ephemeral-build-deps`.
//!
//! That is a directory of the run which distributions are installed into like into any
//! other install base. All builds have it in front of their search path, but nothing that
//! is installed for good may need it, since it is removed at the end of the run. So
//! whether something is there for good is a question for the perl without it.
//!
//! A distribution in there can turn out to be needed for good, and is then installed for
//! good as well. From then on, the first copy must not be found: what is built with it
//! could have its path in it, such as that of a shared library. It cannot be removed
//! either, as what was built before can have that too. So there is a new directory then,
//! with links to everything else, and the old one is no longer searched.
//!
//! The same goes for one that is there for good as well, but in an older version, which
//! would not be found. If the version in here is not one that something allows at runtime,
//! that is built with a [view](Ephemeral::view) without it instead.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use cpan_distribution_build::Perl;

/// Where something is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Place {
    /// Where the configuration says. Without `--ephemeral-build-deps`, that is all there is.
    Permanent,
    Ephemeral,
}

/// The directories, which are removed along with this.
pub(super) struct Ephemeral {
    dir: PathBuf,
    /// The perl to install things for good with.
    perl: Perl,
    current: Mutex<Current>,
}

/// The directory that is searched, and installed into.
struct Current {
    /// How many there were before.
    number: usize,
    dir: PathBuf,
    /// The files in it, by their path from there.
    files: BTreeSet<PathBuf>,
    /// Those of them that each distribution installed.
    installed: HashMap<String, Vec<PathBuf>>,
    /// How many views there were.
    views: usize,
    /// Finds what is in it and what is installed for good. It installs into it.
    perl: Perl,
}

impl Ephemeral {
    /// Create the directory in `run_dir`, for what is built with `perl`.
    pub fn create(run_dir: &Path, perl: &Perl) -> Result<Self> {
        let dir = std::path::absolute(run_dir.join("ephemeral"))
            .with_context(|| format!("the path of {}", run_dir.display()))?;
        // It is in lists that have these between their items: `PERL_MM_OPT` and `PERL5LIB`.
        let separates = |c: char| c.is_whitespace() || c == if cfg!(windows) { ';' } else { ':' };
        if dir.to_string_lossy().contains(separates) {
            bail!(
                "--ephemeral-build-deps cannot use {}: there is a space or path separator in it",
                dir.display()
            );
        }
        let first = dir.join("0");
        fs::create_dir_all(&first).with_context(|| format!("creating {}", first.display()))?;
        Ok(Self {
            perl: perl.clone(),
            current: Mutex::new(Current {
                number: 0,
                files: BTreeSet::new(),
                installed: HashMap::new(),
                views: 0,
                perl: perl_with(perl, &first),
                dir: first,
            }),
            dir,
        })
    }

    /// The perl that finds what is in here and what is installed for good. The one for
    /// something in here also installs there.
    pub fn perl(&self, place: Place) -> Perl {
        let mut perl = self.current.lock().unwrap().perl.clone();
        if place == Place::Permanent {
            perl.install_base = self.perl.install_base.clone();
        }
        perl
    }

    /// The perl that builds something for `place`, and where the scripts for that are. It
    /// does not find what the distributions in `hidden` have in here.
    pub fn view(&self, place: Place, hidden: &BTreeSet<String>) -> Result<(Perl, PathBuf)> {
        if hidden.is_empty() {
            let bin = self.current.lock().unwrap().dir.join("bin");
            return Ok((self.perl(place), bin));
        }
        let mut current = self.current.lock().unwrap();
        let dir = self.dir.join(format!("view-{}", current.views));
        current.views += 1;
        let mut left = current.files.clone();
        for file in hidden.iter().filter_map(|name| current.installed.get(name)) {
            for file in file {
                left.remove(file);
            }
        }
        link(&current.dir, &left, &dir)?;
        let mut perl = perl_with(&self.perl, &dir);
        perl.install_base = match place {
            Place::Permanent => self.perl.install_base.clone(),
            Place::Ephemeral => Some(current.dir.clone()),
        };
        Ok((perl, dir.join("bin")))
    }

    /// The modules in here, which are found before any other, and the distributions that have
    /// each. The first of these is the one that it is found in.
    pub fn providers(&self) -> HashMap<String, Vec<String>> {
        let current = self.current.lock().unwrap();
        let mut found: HashMap<String, Vec<(usize, &String)>> = HashMap::new();
        for (name, files) in &current.installed {
            for (module, rank) in files.iter().filter_map(|file| module_in(&current, file)) {
                found.entry(module).or_default().push((rank, name));
            }
        }
        let sorted = found.into_iter().map(|(module, mut all)| {
            all.sort();
            all.dedup_by(|a, b| a.1 == b.1);
            (
                module,
                all.into_iter().map(|(_, name)| name.clone()).collect(),
            )
        });
        sorted.collect()
    }

    /// Whether nothing was installed in here, or nothing that is still only here.
    pub fn is_empty(&self) -> bool {
        self.current.lock().unwrap().installed.is_empty()
    }

    /// How often something that was found in here was [installed for good](Self::keep).
    pub fn number(&self) -> usize {
        self.current.lock().unwrap().number
    }

    /// Take note of what `distribution`, which was just installed in here, consists of. That is
    /// what all of its releases that were consist of.
    pub fn add(&self, distribution: &str) -> Result<()> {
        let mut current = self.current.lock().unwrap();
        let mut found = BTreeSet::new();
        files(&current.dir, Path::new(""), &mut found)?;
        let new = found.difference(&current.files).cloned().collect();
        let files = current.installed.entry(distribution.to_string());
        files.or_default().extend::<Vec<PathBuf>>(new);
        current.files = found;
        Ok(())
    }

    /// Do not find `distribution` in here any more, if it is, because it was installed for
    /// good with these `modules`. What was built with it still works. If another release is in
    /// here that has more modules, those are still found.
    pub fn keep<'a>(
        &self,
        distribution: &str,
        modules: impl IntoIterator<Item = &'a String>,
    ) -> Result<()> {
        let mut current = self.current.lock().unwrap();
        let Some(files) = current.installed.remove(distribution) else {
            return Ok(());
        };
        let kept: BTreeSet<&str> = modules.into_iter().map(String::as_str).collect();
        let mut others: Vec<String> = Vec::new();
        for (module, _) in files.iter().filter_map(|file| module_in(&current, file)) {
            if !kept.contains(module.as_str()) {
                others.push(module);
            }
        }
        // Each has its own file, and maybe others that are loaded along with it.
        let is_of_others = |file: &PathBuf| match module_in(&current, file) {
            Some((module, _)) => others.contains(&module),
            None => others.iter().any(|module| {
                let dir = Path::new("auto").join(module.replace("::", "/"));
                let mut parents = file.ancestors().skip(1);
                parents.any(|parent| parent.ends_with(&dir))
            }),
        };
        let (left_over, gone): (Vec<PathBuf>, Vec<PathBuf>) =
            files.into_iter().partition(is_of_others);
        if !left_over.is_empty() {
            let name = distribution.to_string();
            current.installed.insert(name, left_over);
        }
        let number = current.number + 1;
        let dir = self.dir.join(number.to_string());
        let mut left = std::mem::take(&mut current.files);
        for file in &gone {
            left.remove(file);
        }
        link(&current.dir, &left, &dir)?;
        current.perl = perl_with(&self.perl, &dir);
        current.number = number;
        current.files = left;
        current.dir = dir;
        Ok(())
    }
}

impl Drop for Ephemeral {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.dir) {
            eprintln!("warning: could not remove {}: {err}", self.dir.display());
        }
    }
}

/// The module that `file` in the `current` directory is, and how many directories are searched
/// before the one that it is in.
fn module_in(current: &Current, file: &Path) -> Option<(String, usize)> {
    let path = current.dir.join(file);
    // One of these can be in another, which is searched later.
    let mut dirs = current.perl.lib.iter().enumerate();
    let (rank, file) = dirs.find_map(|(rank, dir)| Some((rank, path.strip_prefix(dir).ok()?)))?;
    if file.extension()? != "pm" {
        return None;
    }
    let file = file.with_extension("");
    let parts: Option<Vec<&str>> = file.iter().map(|part| part.to_str()).collect();
    Some((parts?.join("::"), rank))
}

/// `perl`, but with `dir` for its install base, and searching that first.
fn perl_with(perl: &Perl, dir: &Path) -> Perl {
    let lib = dir.join("lib/perl5");
    // Perl adds this one itself, but only if it is there when it starts.
    let arch = perl.archname().map(|arch| lib.join(arch));
    let search: Vec<PathBuf> = arch
        .into_iter()
        .chain([lib])
        .chain(perl.lib.iter().cloned())
        .collect();
    let perl = perl.clone().with_lib(search).with_install_base(dir);
    // It asks the interpreter for this once, and each copy has the answer.
    perl.inc();
    perl
}

/// Create the directory `to` with links to the `files` in `from`.
fn link(from: &Path, files: &BTreeSet<PathBuf>, to: &Path) -> Result<()> {
    fs::create_dir(to).with_context(|| format!("creating {}", to.display()))?;
    for file in files {
        let (from, to) = (from.join(file), to.join(file));
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        // Not all file systems have links.
        fs::hard_link(&from, &to)
            .or_else(|_| fs::copy(&from, &to).map(|_| ()))
            .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    }
    Ok(())
}

/// Add the files below `dir` in `root` to `out`. Links are not followed.
fn files(root: &Path, dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<()> {
    let full = root.join(dir);
    let reading = || format!("reading {}", full.display());
    for entry in fs::read_dir(&full).with_context(reading)? {
        let entry = entry.with_context(reading)?;
        let path = dir.join(entry.file_name());
        if entry.file_type().with_context(reading)?.is_dir() {
            files(root, &path, out)?;
        } else {
            out.insert(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_that_would_be_split_is_refused() {
        let perl = Perl::with_perl("perl");
        let base = std::env::temp_dir().join(format!("upt-ephemeral-{}", std::process::id()));
        for name in ["with space", if cfg!(windows) { "a;b" } else { "a:b" }] {
            let err = Ephemeral::create(&base.join(name), &perl).err().unwrap();
            assert!(err.to_string().contains("cannot use"), "{err:#}");
        }
    }

    #[test]
    fn the_directory_is_only_there_as_long_as_it_is_used() {
        let base = std::env::temp_dir().join(format!("upt-ephemeral-run-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let perl = Perl::with_perl("perl")
            .with_install_base("/for/good")
            .with_lib(["/for/good/lib/perl5"]);
        let ephemeral = Ephemeral::create(&base, &perl).unwrap();
        let dir = base.join("ephemeral");
        let inside = ephemeral.perl(Place::Ephemeral);
        assert_eq!(inside.install_base, Some(dir.join("0")));
        assert!(inside.lib[0].starts_with(&dir));
        assert_eq!(inside.lib.last(), perl.lib.last());
        let outside = ephemeral.perl(Place::Permanent);
        assert_eq!(outside.install_base, perl.install_base);
        assert_eq!(outside.lib, inside.lib);
        drop(ephemeral);
        assert!(!dir.exists());
        fs::remove_dir(&base).unwrap();
    }

    #[test]
    fn what_is_kept_is_no_longer_found() {
        let base = std::env::temp_dir().join(format!("upt-ephemeral-keep-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let ephemeral = Ephemeral::create(&base, &Perl::with_perl("perl")).unwrap();
        let install = |file: &str| {
            let dir = ephemeral.perl(Place::Ephemeral).install_base.unwrap();
            let path = dir.join("lib/perl5").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "1;\n").unwrap();
        };
        let is_found = |module: &str| {
            let found = ephemeral.perl(Place::Permanent).module(module);
            found.map(|module| module.path)
        };
        install("Foo/One.pm");
        ephemeral.add("Foo-One").unwrap();
        install("Foo/Two.pm");
        ephemeral.add("Foo-Two").unwrap();
        let before = is_found("Foo::One").unwrap();
        let providers = |modules: &[(&str, &str)]| -> HashMap<String, Vec<String>> {
            let all = modules.iter();
            all.map(|(m, d)| (m.to_string(), vec![d.to_string()]))
                .collect()
        };
        let both = providers(&[("Foo::One", "Foo-One"), ("Foo::Two", "Foo-Two")]);
        assert_eq!(ephemeral.providers(), both);

        let hidden = BTreeSet::from(["Foo-One".to_string()]);
        let (view, _) = ephemeral.view(Place::Permanent, &hidden).unwrap();
        assert!(view.module("Foo::One").is_none());
        assert!(view.module("Foo::Two").is_some());
        assert_eq!(view.install_base, None);
        assert!(is_found("Foo::One").is_some());

        let modules = |name: &str| [format!("Foo::{name}")];
        ephemeral.keep("Foo-Three", &modules("Three")).unwrap();
        assert_eq!(ephemeral.number(), 0);
        ephemeral.keep("Foo-One", &modules("One")).unwrap();
        assert_eq!(ephemeral.number(), 1);
        assert_eq!(is_found("Foo::One"), None);
        assert!(is_found("Foo::Two").is_some());
        assert_eq!(ephemeral.providers(), providers(&[("Foo::Two", "Foo-Two")]));
        assert!(before.is_file());

        // It goes on from there.
        install("Foo/Three.pm");
        ephemeral.add("Foo-Three").unwrap();
        ephemeral.keep("Foo-Two", &modules("Two")).unwrap();
        assert_eq!(is_found("Foo::Two"), None);
        assert!(is_found("Foo::Three").is_some());
        drop(ephemeral);
        fs::remove_dir(&base).unwrap();
    }

    #[test]
    fn what_only_another_release_has_is_still_found() {
        let base = std::env::temp_dir().join(format!("upt-ephemeral-two-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let ephemeral = Ephemeral::create(&base, &Perl::with_perl("perl")).unwrap();
        let install = |files: &[&str]| {
            let dir = ephemeral.perl(Place::Ephemeral).install_base.unwrap();
            for file in files {
                let path = dir.join("lib/perl5").join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, "1;\n").unwrap();
            }
            ephemeral.add("Foo").unwrap();
        };
        install(&[
            "Foo/Old.pm",
            "Foo/Both.pm",
            "auto/Foo/Old/Old.so",
            "auto/Foo/Both/Both.so",
        ]);
        install(&["Foo/Both.pm", "Foo/New.pm"]);
        assert_eq!(ephemeral.providers().len(), 3);

        let kept = ["Foo::Both", "Foo::New"].map(str::to_string);
        ephemeral.keep("Foo", &kept).unwrap();
        let left = HashMap::from([("Foo::Old".to_string(), vec!["Foo".to_string()])]);
        assert_eq!(ephemeral.providers(), left);
        let dir = ephemeral.perl(Place::Ephemeral).install_base.unwrap();
        assert!(dir.join("lib/perl5/auto/Foo/Old/Old.so").exists());
        assert!(!dir.join("lib/perl5/auto/Foo/Both").exists());
        ephemeral.keep("Foo", &["Foo::Old".to_string()]).unwrap();
        assert!(ephemeral.is_empty());
        drop(ephemeral);
        fs::remove_dir(&base).unwrap();
    }

    #[test]
    fn a_module_is_from_where_it_is_found_first() {
        let base = std::env::temp_dir().join(format!("upt-ephemeral-inc-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let ephemeral = Ephemeral::create(&base, &Perl::with_perl("perl")).unwrap();
        let perl = ephemeral.perl(Place::Ephemeral);
        let Some(arch) = perl.archname() else { return };
        let lib = perl.install_base.as_ref().unwrap().join("lib/perl5");
        // Each has one of them in the directory that is searched first.
        for (name, first, last) in [("Foo-A", "One", "Two"), ("Foo-B", "Two", "One")] {
            for (dir, module) in [(lib.join(arch), first), (lib.clone(), last)] {
                fs::create_dir_all(dir.join("Foo")).unwrap();
                fs::write(dir.join(format!("Foo/{module}.pm")), format!("# {name}")).unwrap();
            }
            ephemeral.add(name).unwrap();
        }
        let found = ephemeral.providers();
        assert_eq!(found["Foo::One"], ["Foo-A", "Foo-B"]);
        assert_eq!(found["Foo::Two"], ["Foo-B", "Foo-A"]);
        for (module, name) in [("Foo::One", "Foo-A"), ("Foo::Two", "Foo-B")] {
            let path = perl.module(module).unwrap().path;
            assert_eq!(fs::read_to_string(path).unwrap(), format!("# {name}"));
        }
        assert_eq!(found.len(), 2);
        drop(ephemeral);
        fs::remove_dir(&base).unwrap();
    }
}
