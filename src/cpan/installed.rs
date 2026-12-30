//! Whether what `upt cpan install` was asked for is already installed.
//!
//! For a module, that is when the one perl loads has the version it has in the
//! latest release: [`module_is_current`]. For a distribution, it is when all of
//! the latest release is installed: [`current_versions`].
//!
//! The latter takes more than looking at the modules. Perl itself keeps no such record, and a distribution's version need not be
//! the version of any module in it. So this uses the convention `cpanm` set:
//! each install leaves `<archlib>/.meta/<dist>-<version>/install.json`, naming
//! the release and the modules (with versions) it provided. [`record`] writes
//! one after each `upt cpan install`, and they are read whichever tool they came
//! from.
//!
//! A record can go stale: another tool may since have installed a different
//! release without touching it, or perl can load the modules of a release in
//! another library first. One is believed only while no other release of the
//! distribution has a newer record in the same library, and the modules that
//! perl would load are the ones it lists, from that library.
//!
//! What was installed from a local directory, or from an archive that was given instead of
//! a name, has a record too, but one that says so:
//! whatever its version is, it need not be what was released as that.
//!
//! Any doubt means "not known to be installed".

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use anyhow::{Context, Result};
use cpan_distribution_build::{Dependencies, Dependency, Perl};
use serde::{Deserialize, Serialize};

use super::{Resolved, metadata, split_release_name};
use crate::dist::{same_version, starts_like_version};

/// The parts of `install.json` used here. `cpanm` writes the same fields.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    /// The release, e.g. `JSON-PP-4.16`.
    dist: String,
    #[serde(default)]
    provides: BTreeMap<String, Provided>,
    /// The distribution's main module, and that module's version: *not*
    /// necessarily the version of the release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<serde_json::Value>,
    /// The archive's path under `authors/id/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pathname: Option<String>,
    /// Whether this was installed from a local directory, or from an archive that was not
    /// found by name. Only `upt` writes this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    local: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Provided {
    #[serde(default)]
    file: String,
    /// Usually a string, but nothing stops a tool from writing a number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    version: Option<serde_json::Value>,
}

impl Provided {
    fn version(&self) -> Option<String> {
        match self.version.as_ref()? {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            _ => None,
        }
    }

    /// Whether `file` is the one perl loads for `module`, rather than another
    /// module's file that happens to declare the package too.
    fn is_main_package(&self, module: &str) -> bool {
        let file = self.file.replace('\\', "/");
        let relative = format!("{}.pm", module.replace("::", "/"));
        match file.rsplit_once('/') {
            Some(_) => file == relative || file.ends_with(&format!("/{relative}")),
            // Old distributions keep `Bar.pm`, for `Foo::Bar`, at the top.
            None => relative.rsplit('/').next() == Some(file.as_str()),
        }
    }

    /// Whether `file` is where a distribution keeps what it installs. `cpanm`
    /// also lists modules that only the tests use, such as those in `corpus/`.
    fn is_installed(&self) -> bool {
        let file = self.file.replace('\\', "/");
        file.starts_with("lib/") || !file.contains('/')
    }
}

/// Whether the `module` that `perl` loads is current, given the `latest` version:
/// the one it has in `release`, not the version of `release` itself.
pub(super) fn module_is_current(
    perl: &Perl,
    module: &str,
    latest: Option<&str>,
    release: &Resolved,
) -> bool {
    let Some(found) = as_searched(perl).module(module) else {
        return false;
    };
    match (found.version, latest) {
        (Some(installed), Some(latest)) => same_version(&installed, latest),
        // Without versions to compare, all of the release will do.
        _ => current_versions(perl, release).is_some(),
    }
}

/// `perl`, but one that looks for modules in the order that it does when it runs. That is
/// asked again, since perl only searches the directory for its architecture if that is there,
/// and this run may have made it.
pub(super) fn as_searched(perl: &Perl) -> Perl {
    let now = perl.clone().with_lib(perl.lib.clone());
    let dirs = search_path(&now);
    now.with_lib(dirs)
}

/// If all of `release` is known to be what `perl` has installed, the versions of its modules.
pub(super) fn current_versions(
    perl: &Perl,
    release: &Resolved,
) -> Option<BTreeMap<String, Option<String>>> {
    let searched = as_searched(perl);
    let libraries = libraries(perl, &searched.lib);
    let perl = searched;
    let mut all = libraries.iter();
    let record = all.find_map(|library| recorded(&perl, release, library))?;
    let modules = record.provides.into_iter();
    let modules = modules
        .filter(|(module, provided)| provided.is_main_package(module) && provided.is_installed())
        .map(|(module, provided)| (module, provided.version()));
    Some(modules.collect())
}

/// The record in `library` which shows that `release` is installed there, and is the one
/// that `perl` uses.
fn recorded(perl: &Perl, release: &Resolved, library: &Library) -> Option<Record> {
    let mut records = library.records(&release.distribution);
    let (n, (when, _, record)) = records
        .iter()
        .enumerate()
        .filter(|(_, (_, version, _))| same_version(version, &release.version))
        .max_by_key(|(_, (when, _, _))| *when)?;
    let superseded = records
        .iter()
        .any(|(other, version, _)| other > when && !same_version(version, &release.version));
    let is_it = !record.local && !superseded && still_there(perl, record, library);
    is_it.then(|| records.swap_remove(n).2)
}

/// Whether the modules in `record`, which is from `library`, are the ones `perl`
/// would load. At least one has to have a version that confirms it.
fn still_there(perl: &Perl, record: &Record, library: &Library) -> bool {
    let mut confirmed = false;
    for (module, provided) in &record.provides {
        if !provided.is_main_package(module) {
            continue;
        }
        let Some(found) = perl.module(module) else {
            if provided.is_installed() {
                return false;
            }
            continue;
        };
        if !library.holds(module, &found.path) {
            return false;
        }
        match (provided.version(), found.version) {
            (Some(recorded), Some(installed)) if same_version(&recorded, &installed) => {
                confirmed = true;
            }
            // Some modules have no version, which confirms nothing.
            (None, None) => {}
            // Another version, or one that cannot be compared.
            _ => return false,
        }
    }
    confirmed
}

/// A record: `(when it was written, release version, record)`.
type Found = (SystemTime, String, Record);

/// The directories that one install writes to: one for modules in Perl, one for
/// those specific to the architecture, which also has the records.
struct Library(Vec<PathBuf>);

impl Library {
    /// Whether `path`, with its symbolic links resolved, is where `module` is
    /// in this library.
    fn holds(&self, module: &str, path: &Path) -> bool {
        // The directory that perl searched, not just one that `path` is in:
        // that can be another library's.
        path.ancestors()
            .nth(module.split("::").count())
            .is_some_and(|root| {
                self.0
                    .iter()
                    .any(|dir| fs::canonicalize(dir).is_ok_and(|dir| dir == root))
            })
    }

    /// Every readable record of a release of `distribution`.
    fn records(&self, distribution: &str) -> Vec<Found> {
        records(&self.0, distribution)
    }
}

/// Every readable record of a release of `distribution` in `dirs`.
fn records(dirs: &[PathBuf], distribution: &str) -> Vec<Found> {
    let prefix = format!("{distribution}-");
    let mut out = Vec::new();
    // Only a shortcut, to not read every record: `dist` is what counts.
    for (when, _, record) in read_records(dirs, |name| name.starts_with(&prefix)) {
        // `Foo-Bar-1.0` is not a release of `Foo`.
        let version = record.dist.strip_prefix(&prefix);
        let Some(version) = version.filter(|version| starts_like_version(version)) else {
            continue;
        };
        out.push((when, version.to_string(), record));
    }
    out
}

/// Every readable record in `dirs` in a directory with a name that is `wanted`, with when it
/// was written, and that directory.
fn read_records(
    dirs: &[PathBuf],
    wanted: impl Fn(&str) -> bool,
) -> Vec<(SystemTime, PathBuf, Record)> {
    let mut out = Vec::new();
    for entry in dirs
        .iter()
        .filter_map(|dir| fs::read_dir(dir.join(".meta")).ok())
        .flatten()
        .flatten()
    {
        if !wanted(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let path = entry.path().join("install.json");
        let Ok(when) = fs::metadata(&path).and_then(|meta| meta.modified()) else {
            continue;
        };
        let Some(record) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
        else {
            continue;
        };
        out.push((when, entry.path(), record));
    }
    out
}

/// What something that is installed needs at runtime, as far as it says.
pub(super) struct Needs {
    /// `<dist>-<version>`.
    pub label: String,
    pub distribution: String,
    pub requires: Vec<Dependency>,
    pub conflicts: Vec<Dependency>,
}

/// What the records say about the modules that a perl finds.
pub(super) struct Installed {
    perl: Perl,
    libraries: Vec<Library>,
    /// The library that each is in, and when it was written.
    records: Vec<(usize, SystemTime, PathBuf, Record)>,
    /// Those that have each module.
    modules: HashMap<String, Vec<usize>>,
    /// What was read before.
    needs: RefCell<HashMap<usize, Option<Rc<Needs>>>>,
}

impl Installed {
    /// About everything that `perl` finds.
    pub fn new(perl: &Perl) -> Self {
        Self::in_libraries(perl, libraries(perl, &search_path(perl)))
    }

    /// Only about what is in the install base of `perl`.
    pub fn in_install_base(perl: &Perl) -> Self {
        let lib = perl.install_base.iter().map(|base| base.join("lib/perl5"));
        let library = lib.flat_map(|lib| {
            let arch = perl.archname().map(|arch| lib.join(arch));
            [Some(lib), arch].into_iter().flatten()
        });
        Self::in_libraries(perl, vec![Library(library.collect())])
    }

    fn in_libraries(perl: &Perl, libraries: Vec<Library>) -> Self {
        let mut records = Vec::new();
        for (number, library) in libraries.iter().enumerate() {
            let all = read_records(&library.0, |_| true).into_iter();
            records.extend(all.map(|(when, dir, record)| (number, when, dir, record)));
        }
        let mut modules: HashMap<String, Vec<usize>> = HashMap::new();
        for (number, (.., record)) in records.iter().enumerate() {
            for (module, provided) in &record.provides {
                if provided.is_main_package(module) {
                    modules.entry(module.clone()).or_default().push(number);
                }
            }
        }
        Self {
            perl: perl.clone(),
            libraries,
            records,
            modules,
            needs: RefCell::default(),
        }
    }

    /// The last record of the `module` that is found, unless that is of another version.
    fn record(&self, module: &str) -> Option<usize> {
        let numbers = self.modules.get(module)?;
        let found = self.perl.module(module)?;
        let is_it = |number: &usize| {
            let (library, _, _, record) = &self.records[*number];
            let is_same = match (record.provides[module].version(), &found.version) {
                (Some(recorded), Some(installed)) => same_version(&recorded, installed),
                (None, None) => true,
                _ => false,
            };
            is_same && self.libraries[*library].holds(module, &found.path)
        };
        let numbers = numbers.iter().copied().filter(is_it);
        numbers.max_by_key(|number| self.records[*number].1)
    }

    /// What the distribution needs that `module` is found in, if there is a record of that
    /// which says so.
    pub fn needs(&self, module: &str) -> Option<Rc<Needs>> {
        self.needs_of(self.record(module)?)
    }

    fn needs_of(&self, number: usize) -> Option<Rc<Needs>> {
        let read = || {
            let (_, _, dir, record) = &self.records[number];
            // Without it, or if it is not valid, nothing is known.
            let meta = metadata::read(dir, metadata::MYMETA).ok()??;
            let runtime = Dependencies::from_meta(&meta).runtime;
            let name = split_release_name(&record.dist).map(|(name, _)| name);
            Some(Rc::new(Needs {
                label: record.dist.clone(),
                distribution: name.unwrap_or_else(|| record.dist.clone()),
                requires: runtime.requires,
                conflicts: runtime.conflicts,
            }))
        };
        let mut known = self.needs.borrow_mut();
        known.entry(number).or_insert_with(read).clone()
    }

    /// What each of the distributions needs that a module is found in.
    pub fn all(&self) -> Vec<Rc<Needs>> {
        let numbers: BTreeSet<usize> = (self.modules.keys())
            .filter_map(|module| self.record(module))
            .collect();
        let all = numbers.into_iter();
        all.filter_map(|number| self.needs_of(number)).collect()
    }
}

/// The directories `perl` searches for modules, in order. An install base that is
/// not among them comes first, as it does for prerequisites.
fn search_path(perl: &Perl) -> Vec<PathBuf> {
    let mut dirs = perl.inc().to_vec();
    if dirs.is_empty() {
        dirs = perl.lib.clone();
    }
    if let Some(base) = perl.install_base.as_ref().map(|b| b.join("lib/perl5"))
        && !dirs.contains(&base)
    {
        let arch = perl.archname().map(|arch| base.join(arch));
        dirs.splice(0..0, arch.into_iter().chain([base]));
    }
    dirs
}

/// The libraries that `dirs`, from [`search_path`], belong to.
fn libraries(perl: &Perl, dirs: &[PathBuf]) -> Vec<Library> {
    let arch = |dir: &Path| perl.archname().map(|arch| dir.join(arch));
    let mut config = config(perl);
    let mut out = Vec::new();
    for (lib, archlib) in CONFIG_LIBRARIES {
        if let (Some(lib), Some(archlib)) = (config.remove(lib), config.remove(archlib)) {
            // `cpanm` has its records in `lib/archname` even if that is not
            // `archlib`.
            let extra = arch(&lib).filter(|dir| *dir != archlib);
            out.push(Library([lib, archlib].into_iter().chain(extra).collect()));
        }
    }
    for dir in dirs {
        let known = out.iter().any(|library| library.0.contains(dir));
        // This one goes with its parent.
        let nested = dir
            .parent()
            .is_some_and(|up| dirs.iter().any(|d| d == up) && arch(up).as_ref() == Some(dir));
        if !known && !nested {
            out.push(Library(
                [dir.clone()].into_iter().chain(arch(dir)).collect(),
            ));
        }
    }
    out
}

/// The versions of the modules in `dist_dir`'s `blib`, which is what gets installed.
pub(super) fn built_versions(perl: &Perl, dist_dir: &Path) -> BTreeMap<String, Option<String>> {
    let all = built_modules(perl, dist_dir).into_iter();
    all.map(|(module, provided)| (module, provided.version()))
        .collect()
}

/// Record that `release`, built in `dist_dir`, has just been installed.
pub(super) fn record(perl: &Perl, release: &Resolved, dist_dir: &Path, local: bool) -> Result<()> {
    let label = release.label();
    let provides = built_modules(perl, dist_dir);
    let name = release.distribution.replace('-', "::");
    let version = provides
        .get(&name)
        .and_then(Provided::version)
        .unwrap_or_else(|| release.version.clone());
    let record = Record {
        dist: label.clone(),
        provides,
        target: Some(name.clone()),
        name: Some(name),
        version: Some(version.into()),
        pathname: release
            .url
            .split_once("/authors/id/")
            .filter(|_| !local)
            .map(|(_, path)| path.to_string()),
        local,
    };

    let dir = install_arch(perl)?.join(".meta").join(label);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join("install.json");
    fs::write(&path, serde_json::to_vec(&record)?)
        .with_context(|| format!("writing {}", path.display()))?;
    let mymeta = dist_dir.join("MYMETA.json");
    if mymeta.is_file() {
        fs::copy(&mymeta, dir.join("MYMETA.json"))
            .with_context(|| format!("copying {}", mymeta.display()))?;
    }
    Ok(())
}

/// The architecture-specific library directory the install step writes to.
fn install_arch(perl: &Perl) -> Result<PathBuf> {
    if let Some(base) = &perl.install_base {
        let arch = perl
            .archname()
            .context("perl did not report its archname")?;
        return Ok(base.join("lib/perl5").join(arch));
    }
    // Not always `sitelibexp/archname`: it is not in Debian's perl.
    config(perl)
        .remove("sitearchexp")
        .context("perl did not report its site library")
}

/// The names in `%Config` of the directories of each library perl comes with.
const CONFIG_LIBRARIES: [(&str, &str); 3] = [
    ("sitelibexp", "sitearchexp"),
    ("vendorlibexp", "vendorarchexp"),
    ("privlibexp", "archlibexp"),
];

/// The directories of [`CONFIG_LIBRARIES`] in `perl`'s configuration, by the name they have in
/// `%Config`. Empty when it cannot be run.
fn config(perl: &Perl) -> HashMap<String, PathBuf> {
    const SCRIPT: &str = "use Config; print map { qq($_\\t$Config{$_}\\n) } \
         grep { $Config{$_} } \
         qw(sitelibexp sitearchexp vendorlibexp vendorarchexp privlibexp archlibexp);";
    let Ok(output) = perl.perl_command().args(["-e", SCRIPT]).output() else {
        return HashMap::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(key, dir)| (key.to_string(), PathBuf::from(dir)))
        .collect()
}

/// The modules in `dist_dir`'s `blib`, which is what gets installed.
fn built_modules(perl: &Perl, dist_dir: &Path) -> BTreeMap<String, Provided> {
    let mut provides = BTreeMap::new();
    for root in ["blib/lib", "blib/arch"].map(|dir| dist_dir.join(dir)) {
        let blib = perl.clone().with_lib([&root]);
        let mut files = Vec::new();
        find_modules(&root, &mut files);
        for file in files {
            let Ok(relative) = file.strip_prefix(&root) else {
                continue;
            };
            let parts: Vec<_> = relative
                .with_extension("")
                .iter()
                .map(|part| part.to_string_lossy().into_owned())
                .collect();
            let module = parts.join("::");
            // `None` when the path does not make a module name.
            let Some(found) = blib.module(&module) else {
                continue;
            };
            let provided = Provided {
                file: format!("lib/{}.pm", parts.join("/")),
                version: found.version.map(Into::into),
            };
            provides.insert(module, provided);
        }
    }
    provides
}

/// Collect the `.pm` files under `dir`.
fn find_modules(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        // Not following links, which could go in circles.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            find_modules(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "pm") {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn distribution_is_current(perl: &Perl, release: &Resolved) -> bool {
        current_versions(perl, release).is_some()
    }

    /// An install base, deleted when dropped.
    struct Base(PathBuf);

    impl Drop for Base {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Base {
        fn new(tag: &str) -> Self {
            let name = format!("upt-installed-{tag}-{}", std::process::id());
            let base = Base(std::env::temp_dir().join(name));
            let _ = fs::remove_dir_all(&base.0);
            fs::create_dir_all(base.0.join("lib/perl5/Acme/UPT")).unwrap();
            base
        }

        /// No interpreter to run, so only this base is searched.
        fn perl(&self) -> Perl {
            Perl::with_perl("/nonexistent/perl").with_lib([self.0.join("lib/perl5")])
        }

        fn module(&self, version: &str) {
            let text = format!("package Acme::UPT::Mod;\n{version}\n1;\n");
            fs::write(self.0.join("lib/perl5/Acme/UPT/Mod.pm"), text).unwrap();
        }

        /// Write a record like cpanm's, `age` seconds old.
        fn record(&self, dist: &str, module_version: &str, age: u64) {
            let dir = self.0.join("lib/perl5/.meta").join(dist);
            fs::create_dir_all(&dir).unwrap();
            let json = format!(
                r#"{{"dist":"{dist}","name":"Acme::UPT::Mod","version":{module_version},
                    "provides":{{
                      "Acme::UPT::Mod":{{"file":"lib/Acme/UPT/Mod.pm","version":{module_version}}},
                      "Acme::UPT::Inner":{{"file":"lib/Acme/UPT/Mod.pm","version":"9"}}
                    }}}}"#
            );
            let path = dir.join("install.json");
            fs::write(&path, json).unwrap();
            let when = SystemTime::now() - Duration::from_secs(age);
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(when).unwrap();
        }

        /// Whether this release of the distribution is known to be installed.
        fn has(&self, version: &str) -> bool {
            distribution_is_current(&self.perl(), &release("Acme-UPT-Mod", version))
        }

        /// Whether the module is current when release 2.0 has this version of it.
        fn has_module(&self, module: &str, latest: Option<&str>) -> bool {
            let release = release("Acme-UPT-Mod", "2.0");
            module_is_current(&self.perl(), module, latest, &release)
        }
    }

    fn release(distribution: &str, version: &str) -> Resolved {
        Resolved {
            distribution: distribution.to_string(),
            version: version.to_string(),
            url: String::new(),
            checksum: None,
            archive_name: String::new(),
        }
    }

    /// A stand-in for perl, whose architecture is called `arch`, that reports
    /// this `@INC` and these directories.
    #[cfg(unix)]
    fn fake_perl(base: &Base, inc: &[&Path], config: &[(&str, &Path)]) -> Perl {
        let mut report = "archname\tarch\n".to_string();
        for dir in inc {
            report += &format!("inc\t{}\n", dir.display());
        }
        for (key, dir) in config {
            report += &format!("{key}\t{}\n", dir.display());
        }
        let path = base.0.join("perl");
        // Written by another process: if this one had it open for writing, a
        // child that another test starts could keep it from being run.
        let status = std::process::Command::new("sh")
            .args(["-c", r#"printf '%s' "$2" > "$1" && chmod +x "$1""#, "sh"])
            .arg(&path)
            .arg(format!("#!/bin/sh\ncat <<'END'\n{report}END\n"))
            .status()
            .unwrap();
        assert!(status.success());
        Perl::with_perl(path)
    }

    /// Records are found where they are written, and nowhere else.
    #[cfg(unix)]
    #[test]
    fn records_go_to_the_architecture_library() {
        let base = Base::new("sitearch");
        let (lib, arch) = (base.0.join("share/perl"), base.0.join("lib/arch/perl"));
        let dist = base.0.join("dist");
        for dir in [&lib, &dist.join("blib/lib")] {
            fs::create_dir_all(dir.join("Acme")).unwrap();
            let text = "package Acme::Mod;\nour $VERSION = '0.5';\n1;\n";
            fs::write(dir.join("Acme/Mod.pm"), text).unwrap();
        }
        let config = [("sitelibexp", lib.as_path()), ("sitearchexp", &arch)];
        let perl = fake_perl(&base, &[&arch, &lib], &config);
        let release = release("Acme-Mod", "2.0");
        assert!(!distribution_is_current(&perl, &release));
        record(&perl, &release, &dist, false).unwrap();
        assert!(arch.join(".meta/Acme-Mod-2.0/install.json").is_file());
        assert!(!lib.join("arch").exists());
        assert!(distribution_is_current(&perl, &release));

        // An install base always has the same layout.
        let install = base.0.join("base");
        let perl = perl.with_install_base(&install);
        record(&perl, &release, &dist, false).unwrap();
        let expected = "lib/perl5/arch/.meta/Acme-Mod-2.0/install.json";
        assert!(install.join(expected).is_file());
    }

    /// Write a module at version 0.5 to `lib`, and a record of `dist` that has it
    /// to `lib/arch`, `age` seconds old.
    #[cfg(unix)]
    fn install(lib: &Path, dist: &str, age: u64) {
        fs::create_dir_all(lib.join("Acme")).unwrap();
        for name in ["Mod", "Other"] {
            let text = format!("package Acme::{name};\nour $VERSION = '0.5';\n1;\n");
            fs::write(lib.join(format!("Acme/{name}.pm")), text).unwrap();
        }
        let dir = lib.join("arch/.meta").join(dist);
        fs::create_dir_all(&dir).unwrap();
        let json = format!(
            r#"{{"dist":"{dist}","provides":{{
                  "Acme::Mod":{{"file":"lib/Acme/Mod.pm","version":"0.5"}},
                  "Acme::Other":{{"file":"lib/Acme/Other.pm","version":"0.5"}}}}}}"#
        );
        let file = dir.join("install.json");
        fs::write(&file, json).unwrap();
        let when = SystemTime::now() - Duration::from_secs(age);
        let file = fs::File::options().write(true).open(file).unwrap();
        file.set_modified(when).unwrap();
    }

    /// Which library perl searches first matters, and not which record is newer.
    #[cfg(unix)]
    #[test]
    fn a_record_counts_only_for_the_library_perl_uses() {
        let base = Base::new("inc");
        let (old, new) = (base.0.join("old"), base.0.join("new"));
        for (old_age, new_age) in [(0, 60), (60, 0)] {
            install(&old, "Acme-Mod-1.0", old_age);
            install(&new, "Acme-Mod-2.0", new_age);
            for (inc, first, second) in [([&old, &new], "1.0", "2.0"), ([&new, &old], "2.0", "1.0")]
            {
                let [a, b] = inc.map(|dir| dir.as_path());
                let (a_arch, b_arch) = (a.join("arch"), b.join("arch"));
                let perl = fake_perl(&base, &[&a_arch, a, &b_arch, b], &[]);
                assert!(distribution_is_current(&perl, &release("Acme-Mod", first)));
                assert!(!distribution_is_current(
                    &perl,
                    &release("Acme-Mod", second)
                ));
            }
        }

        // With a module from each, neither release is what perl uses.
        fs::remove_file(old.join("Acme/Other.pm")).unwrap();
        let perl = fake_perl(&base, &[&old, &new], &[]);
        for version in ["1.0", "2.0"] {
            assert!(!distribution_is_current(
                &perl,
                &release("Acme-Mod", version)
            ));
        }

        // A module can as well be in the architecture's directory.
        fs::rename(new.join("Acme"), new.join("arch/Acme")).unwrap();
        let perl = fake_perl(&base, &[&new.join("arch"), &new], &[]);
        assert!(distribution_is_current(&perl, &release("Acme-Mod", "2.0")));
    }

    /// Not those in another record of the same release, even if that is newer.
    #[cfg(unix)]
    #[test]
    fn the_versions_are_those_of_what_perl_uses() {
        let base = Base::new("versions");
        let (used, other) = (base.0.join("used"), base.0.join("other"));
        for local in ["", r#""local":true,"#] {
            install(&used, "Acme-Mod-1.0", 60);
            install(&other, "Acme-Mod-1.0", 0);
            let file = other.join("arch/.meta/Acme-Mod-1.0/install.json");
            let text = fs::read_to_string(&file).unwrap();
            let text = text
                .replace("0.5", "0.9")
                .replacen('{', &format!("{{{local}"), 1);
            fs::write(&file, text).unwrap();
            for name in ["Mod", "Other"] {
                let text = format!("package Acme::{name};\nour $VERSION = '0.9';\n1;\n");
                fs::write(other.join(format!("Acme/{name}.pm")), text).unwrap();
            }
            let versions = |first: &Path, second: &Path| {
                let arch = [first.join("arch"), second.join("arch")];
                let perl = fake_perl(&base, &[&arch[0], first, &arch[1], second], &[]);
                let found = current_versions(&perl, &release("Acme-Mod", "1.0"));
                found.map(|all| all["Acme::Mod"].clone().unwrap())
            };
            assert_eq!(versions(&used, &other).as_deref(), Some("0.5"));
            let expected = if local.is_empty() { Some("0.9") } else { None };
            assert_eq!(versions(&other, &used).as_deref(), expected);
        }
    }

    #[test]
    fn the_release_version_counts_and_not_the_modules() {
        let base = Base::new("release");
        base.module("our $VERSION = '0.5';");
        assert!(!base.has("2.10"), "nothing says so");
        base.record("Acme-UPT-Mod-2.10", r#""0.5""#, 0);
        assert!(base.has("2.10"));
        assert!(base.has("2.100"), "the same number to perl");
        assert!(!base.has("2.11"), "outdated");
        assert!(!base.has("0.5"), "the module's version");
    }

    #[test]
    fn v_strings_compare_like_perl_does() {
        let base = Base::new("vstring");
        base.module("our $VERSION = 'v1.2.0';");
        base.record("Acme-UPT-Mod-v1.10.0", r#""1.2.0""#, 0);
        assert!(base.has("v1.10.0"));
        assert!(base.has("1.10.0"));
        assert!(!base.has("v1.9.0"));
        assert!(!base.has("v1.11.0"));
    }

    #[test]
    fn a_stale_record_is_not_believed() {
        let base = Base::new("stale");
        base.record("Acme-UPT-Mod-2.0", r#""2.0""#, 60);
        assert!(!base.has("2.0"), "the module is gone");
        base.module("our $VERSION = '1.0';");
        assert!(!base.has("2.0"), "another version replaced it");
        base.module("our $VERSION = '2.0';");
        assert!(base.has("2.0"));
        base.record("Acme-UPT-Mod-1.0", r#""2.0""#, 120);
        assert!(base.has("2.0"), "an older record does not matter");
        base.record("Acme-UPT-Mod-Extra-1.0", r#""2.0""#, 0);
        assert!(base.has("2.0"), "nor another distribution's");
        base.record("Acme-UPT-Mod-1.0", r#""2.0""#, 0);
        assert!(!base.has("2.0"), "a newer record of another release does");
    }

    #[test]
    fn a_distribution_needs_a_record() {
        let base = Base::new("module");
        base.module("our $VERSION = '2.0';");
        assert!(!base.has("2.0"), "the module's version is not enough");
        base.record("Acme-UPT-Mod-1.0", r#""1.0""#, 0);
        assert!(!base.has("2.0"), "nor with another record");
        base.record("Acme-UPT-Mod-2.0", r#""1.0""#, 0);
        assert!(!base.has("2.0"), "nor with a wrong one");
    }

    #[test]
    fn a_module_needs_only_its_own_version() {
        let base = Base::new("spec");
        let module = "Acme::UPT::Mod";
        assert!(!base.has_module(module, Some("0.5")), "absent");
        base.module("our $VERSION = '0.5';");
        assert!(base.has_module(module, Some("0.5")));
        assert!(base.has_module(module, Some("0.50")), "the same to perl");
        assert!(!base.has_module(module, Some("0.6")), "outdated");
        assert!(
            !base.has_module(module, Some("2.0")),
            "the release's version"
        );
        // Even if the rest of the release is not there.
        base.record("Acme-UPT-Mod-1.0", r#""0.5""#, 0);
        assert!(base.has_module(module, Some("0.5")));
        assert!(!base.has("2.0"));
        // A record does not make up for the wrong version.
        base.record("Acme-UPT-Mod-2.0", r#""0.5""#, 0);
        assert!(!base.has_module(module, Some("0.6")));
    }

    #[test]
    fn a_module_without_a_version_needs_the_whole_release() {
        let base = Base::new("versionless");
        let module = "Acme::UPT::Mod";
        base.module("our $VERSION = '0.5';");
        assert!(!base.has_module(module, None), "nothing to compare with");
        base.record("Acme-UPT-Mod-2.0", r#""0.5""#, 0);
        assert!(base.has_module(module, None));
        assert!(!base.has_module("Acme::UPT::Gone", None), "absent");
    }

    #[test]
    fn every_recorded_version_has_to_be_confirmed() {
        let base = Base::new("every");
        let other = |version: &str| {
            let text = format!("package Acme::UPT::Other;\n{version}\n1;\n");
            fs::write(base.0.join("lib/perl5/Acme/UPT/Other.pm"), text).unwrap();
        };
        let record = |version: &str| {
            let dir = base.0.join("lib/perl5/.meta/Acme-UPT-Mod-2.0");
            fs::create_dir_all(&dir).unwrap();
            let json = format!(
                r#"{{"dist":"Acme-UPT-Mod-2.0","provides":{{
                      "Acme::UPT::Mod":{{"file":"lib/Acme/UPT/Mod.pm","version":"0.5"}},
                      "Acme::UPT::Other":{{"file":"lib/Acme/UPT/Other.pm"{version}}}
                    }}}}"#
            );
            fs::write(dir.join("install.json"), json).unwrap();
        };
        base.module("our $VERSION = '0.5';");
        other("our $VERSION = '0.7';");
        record(r#","version":"0.7""#);
        assert!(base.has("2.0"));
        other("our $VERSION = compute();");
        assert!(!base.has("2.0"), "the installed version is unknown");
        record("");
        assert!(base.has("2.0"), "a module without a version");
    }

    #[test]
    fn modules_that_only_tests_use_can_be_missing() {
        let base = Base::new("corpus");
        base.module("our $VERSION = '0.5';");
        for (file, current) in [("corpus/lib2", true), ("lib", false)] {
            let dir = base.0.join("lib/perl5/.meta/Acme-UPT-Mod-2.0");
            fs::create_dir_all(&dir).unwrap();
            let json = format!(
                r#"{{"dist":"Acme-UPT-Mod-2.0","provides":{{
                      "Acme::UPT::Mod":{{"file":"lib/Acme/UPT/Mod.pm","version":"0.5"}},
                      "Acme::UPT::Gone":{{"file":"{file}/Acme/UPT/Gone.pm"}}
                    }}}}"#
            );
            fs::write(dir.join("install.json"), json).unwrap();
            assert_eq!(base.has("2.0"), current, "{file}");
        }
    }

    #[test]
    fn unknown_versions_are_not_evidence() {
        let base = Base::new("unknown");
        base.module("");
        base.record("Acme-UPT-Mod-2.0", r#""0.5""#, 0);
        assert!(!base.has("2.0"), "the module has no version");
        base.module("our $VERSION = '0.5';");
        base.record("Acme-UPT-Mod-2.0", "null", 0);
        assert!(!base.has("2.0"), "the record has no version");
        let path = base.0.join("lib/perl5/.meta/Acme-UPT-Mod-2.0/install.json");
        fs::write(path, "not json").unwrap();
        assert!(!base.has("2.0"), "the record is unreadable");
    }
}
