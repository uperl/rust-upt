//! Building and installing a distribution without running its `Makefile.PL` or
//! `Build.PL`, if its metadata says that this is possible: `x_static_install`.
//!
//! This follows version 1 of [`CPAN::Static::Spec`], and where that leaves something
//! open, its reference implementation, `CPAN::Static::Install`. What is to be done is
//! worked out here. `static_install.pl` only calls modules that come with perl:
//! `AutoSplit`, `Pod::Man`, `Test::Harness` and `ExtUtils::Install`, which also writes the
//! packlist. So nothing has to be installed for this.
//!
//! [`choose`] decides before anything is run. A step that fails is never tried again in
//! the other way: that could hide a test that fails.
//!
//! [`CPAN::Static::Spec`]: https://metacpan.org/pod/CPAN::Static::Spec

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use cpan_distribution_build::{Distribution, Perl};
use serde_json::Value;

const SCRIPT: &str = include_str!("static_install.pl");

/// The key in the metadata, and the only version of the specification there is.
const KEY: &str = "x_static_install";
const VERSION: f64 = 1.0;

/// Where what is built goes, like with the other tools.
const BLIB: &str = "blib";

/// How to install a distribution that is eligible.
#[derive(Debug)]
pub(super) struct StaticInstall {
    root: PathBuf,
    pub perl: Perl,
    /// The name in the metadata.
    name: String,
    config: HashMap<String, String>,
}

/// Whether to install `dist` like this. If not, but it does declare
/// `x_static_install`, the error is why.
pub(super) fn choose(dist: &Distribution) -> Result<Option<StaticInstall>, String> {
    let Some(meta) = &dist.distribution_meta else {
        return Ok(None);
    };
    let Some(declared) = meta.custom.get(KEY) else {
        return Ok(None);
    };
    // Zero is how to say no.
    match version(declared) {
        Some(0.0) => return Ok(None),
        Some(VERSION) => {}
        _ => return Err(format!("{KEY} {declared} is not supported")),
    }
    if meta.dynamic_config {
        return Err("its metadata says that it has to be configured".to_string());
    }
    if !is_plain_name(&meta.name) {
        return Err(format!("{:?} is not a usable name", meta.name));
    }
    let root = &dist.root;
    if !root.join("META.json").is_file() {
        return Err("it has no META.json".to_string());
    }
    if fs::symlink_metadata(root.join(BLIB)).is_ok() {
        return Err(format!("it comes with a {BLIB}"));
    }
    if let Some(file) = needs_script(root).map_err(|err| format!("{err:#}"))? {
        return Err(format!("{} has to be built", file.display()));
    }
    let config = perl_config(&dist.perl).map_err(|err| format!("{err:#}"))?;
    if let Some(module) = config.get("missing") {
        return Err(format!("the perl has no {module}"));
    }
    Ok(Some(StaticInstall {
        root: root.clone(),
        perl: dist.perl.clone(),
        name: meta.name.clone(),
        config,
    }))
}

/// A version of the specification, which can be a number or a string.
fn version(declared: &Value) -> Option<f64> {
    match declared {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Whether a distribution's name can be used for that of a directory.
fn is_plain_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.+".contains(c))
}

/// A file that says that copying is not enough, whatever the metadata says.
fn needs_script(root: &Path) -> Result<Option<PathBuf>> {
    let has = |file: &PathBuf, extensions: &[&str]| {
        file.extension()
            .is_some_and(|found| extensions.iter().any(|extension| found == *extension))
    };
    let top = files(root, "", false)?;
    if let Some(file) = top.into_iter().find(|file| has(file, &["xs"])) {
        return Ok(Some(file));
    }
    let lib = files(root, "lib", true)?;
    if let Some(file) = lib.into_iter().find(|file| has(file, &["xs", "PL"])) {
        return Ok(Some(file));
    }
    // These need a wrapper there, and what makes it is not always in perl.
    if cfg!(windows) {
        return Ok(files(root, "script", false)?.into_iter().next());
    }
    Ok(None)
}

/// What the `perl` was built with. `missing` is a module that is needed here but not
/// there: some systems have packages for parts of perl.
fn perl_config(perl: &Perl) -> Result<HashMap<String, String>> {
    const QUERY: &str = "use Config; \
        for (qw(archname man1ext man3ext startperl installsitelib installsitearch \
            installsitebin installsitescript installsiteman1dir installsiteman3dir)) { \
            my $v = $Config{$_}; print qq($_\\t$v\\n) if defined $v && $v =~ /\\S/ } \
        print qq(version\\t$]\\n); \
        for (qw(AutoSplit ExtUtils::Install Pod::Man Test::Harness)) { \
            eval qq(require $_; 1) or print qq(missing\\t$_\\n) }";
    let out = perl
        .perl_command()
        .args(["-e", QUERY])
        .output()
        .context("asking perl for its configuration")?;
    if !out.status.success() {
        bail!("asking perl for its configuration failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect())
}

/// The files in the directory `dir` of `root`, by their path from there, in order. There
/// need not be such a directory. A link to a file is one, but one to a directory is not
/// looked into.
fn files(root: &Path, dir: &str, recursive: bool) -> Result<Vec<PathBuf>> {
    fn walk(root: &Path, dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
        let full = root.join(dir);
        let reading = || format!("reading {}", full.display());
        for entry in fs::read_dir(&full).with_context(reading)? {
            let entry = entry.with_context(reading)?;
            let path = dir.join(entry.file_name());
            if entry.file_type().with_context(reading)?.is_dir() {
                if recursive {
                    walk(root, &path, recursive, out)?;
                }
            } else if fs::metadata(root.join(&path)).is_ok_and(|meta| meta.is_file()) {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if root.join(dir).is_dir() {
        walk(root, Path::new(dir), recursive, &mut out)?;
    }
    out.sort();
    Ok(out)
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension().is_some_and(|found| found == extension)
}

/// Whether there is documentation in a file, which may not be text at all.
fn contains_pod(content: &[u8]) -> bool {
    !content.contains(&0)
        && content.split(|byte| *byte == b'\n').any(|line| {
            [&b"=head"[..], b"=pod", b"=item"]
                .iter()
                .any(|command| line.starts_with(command))
        })
}

/// A script with the `startperl` of the perl it is installed for, if it is for perl.
fn with_shebang(content: Vec<u8>, startperl: &str) -> Vec<u8> {
    let end = content
        .iter()
        .position(|byte| *byte == b'\n')
        .unwrap_or(content.len());
    let Some(rest) = std::str::from_utf8(&content[..end])
        .ok()
        .and_then(|line| line.strip_prefix("#!"))
        .map(str::trim_start)
        .and_then(|command| {
            let name = command.split_whitespace().next()?;
            let directory = match name.rfind('/') {
                Some(slash) if name.starts_with('/') => slash + 1,
                Some(_) => return None,
                None => 0,
            };
            command[directory..].strip_prefix("perl")
        })
        // Not e.g. `perl5.8`.
        .filter(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    else {
        return content;
    };
    [startperl.as_bytes(), rest.as_bytes(), &content[end..]].concat()
}

/// The name of the manual page of the module in `file`, which is in `lib`.
fn module_page(file: &Path) -> String {
    let separator = if cfg!(any(windows, target_os = "cygwin")) {
        "."
    } else {
        "::"
    };
    let names: Vec<_> = file
        .with_extension("")
        .iter()
        .skip(1)
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.join(separator)
}

/// Things to do for `static_install.pl`.
#[derive(Default)]
struct List(Vec<u8>);

impl List {
    fn push(&mut self, item: impl AsRef<Path>) {
        self.0
            .extend_from_slice(item.as_ref().as_os_str().as_encoded_bytes());
        self.0.push(0);
    }
}

impl StaticInstall {
    /// The version of the perl, as in `$]`.
    pub fn perl_version(&self) -> &str {
        self.config.get("version").map_or("", String::as_str)
    }

    /// Do what is to be done for a `step` before the command that it ends with, if there
    /// is one, and tell about it in `output`.
    pub fn prepare(&self, step: &str, output: &mut String) -> Result<Option<Command>> {
        match step {
            "configure" => self.configure(output).map(|()| None),
            "build" => self.build(output),
            "test" => self.test(output),
            "install" => self.install().map(Some),
            other => unreachable!("unknown build step {other}"),
        }
    }

    /// Write the `MYMETA.json` that has the final prerequisites.
    fn configure(&self, output: &mut String) -> Result<()> {
        let path = self.root.join("META.json");
        let text = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut meta: Value =
            serde_json::from_slice(&text).with_context(|| format!("reading {}", path.display()))?;
        meta["dynamic_config"] = 0.into();
        let path = self.root.join("MYMETA.json");
        // It can come with one, and that can be a link.
        match fs::remove_file(&path) {
            Err(err) if err.kind() != ErrorKind::NotFound => Err(err),
            _ => fs::write(&path, format!("{meta:#}\n")),
        }
        .with_context(|| format!("writing {}", path.display()))?;
        output.push_str("Writing MYMETA.json\n");
        Ok(())
    }

    /// Fill `blib` with what is to be installed.
    fn build(&self, output: &mut String) -> Result<Option<Command>> {
        let mut todo = List::default();
        let mut any = false;
        let man3 = self.config.contains_key("installsiteman3dir");
        let man1 = self.config.contains_key("installsiteman1dir");
        self.create_dir(&Path::new(BLIB).join("arch"))?;

        // The documentation in a `.pod` file comes after, and instead of, that of the
        // module next to it.
        let (pods, modules): (Vec<_>, Vec<_>) = files(&self.root, "lib", true)?
            .into_iter()
            .filter(|file| has_extension(file, "pm") || has_extension(file, "pod"))
            .partition(|file| has_extension(file, "pod"));
        let mut pages = HashMap::new();
        for file in modules.iter().chain(&pods) {
            let to = Path::new(BLIB).join(file);
            let content = self.stage(file, &to, false, output)?;
            if has_extension(file, "pm") && find(&content, b"AutoLoader") {
                for item in [
                    "autosplit".as_ref(),
                    &*to,
                    "blib/lib/auto".as_ref(),
                    "".as_ref(),
                ] {
                    todo.push(item);
                }
                any = true;
            }
            if man3 && contains_pod(&content) {
                pages.insert(module_page(file), file);
            }
        }
        let mut pages: Vec<_> = pages
            .into_iter()
            .map(|(page, file)| ("libdoc", "man3ext", page, file.clone()))
            .collect();
        for file in files(&self.root, "script", false)? {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            // The reference implementation only makes a manual page of these.
            let content = if has_extension(&file, "pod") {
                fs::read(self.root.join(&file))
                    .with_context(|| format!("reading {}", file.display()))?
            } else {
                self.stage(&file, &Path::new(BLIB).join(&file), true, output)?
            };
            if man1 && contains_pod(&content) {
                pages.push(("bindoc", "man1ext", name.into_owned(), file.clone()));
            }
        }
        // `module-share` is not in the specification, but in the reference implementation.
        let shared = Path::new(BLIB).join("lib/auto/share");
        for (dir, to) in [
            ("share", shared.join("dist").join(&self.name)),
            ("module-share", shared.join("module")),
        ] {
            for file in files(&self.root, dir, true)? {
                let below = file.strip_prefix(dir).expect("it is in there");
                self.stage(&file, &to.join(below), false, output)?;
            }
        }

        pages.sort();
        for (dir, extension, page, file) in pages {
            let section = self.config.get(extension).map_or("", String::as_str);
            let dir = Path::new(BLIB).join(dir);
            self.create_dir(&dir)?;
            todo.push("man");
            todo.push(file);
            todo.push(dir.join(format!("{page}.{section}")));
            todo.push(section);
            any = true;
        }
        any.then(|| self.command("build", &todo)).transpose()
    }

    /// Run the tests, if there are any.
    fn test(&self, output: &mut String) -> Result<Option<Command>> {
        let mut todo = List::default();
        let tests = files(&self.root, "t", true)?;
        let tests: Vec<_> = tests
            .iter()
            .filter(|file| has_extension(file, "t"))
            .collect();
        if tests.is_empty() {
            output.push_str("No tests defined.\n");
            return Ok(None);
        }
        for test in tests {
            todo.push(test);
        }
        let mut command = self.command("test", &todo)?;
        // As with `make test`: there are tests that rely on it.
        if std::env::var_os("PERL_USE_UNSAFE_INC").is_none() {
            command.env("PERL_USE_UNSAFE_INC", "1");
        }
        Ok(Some(command))
    }

    /// Install what is in `blib`, and a packlist.
    fn install(&self) -> Result<Command> {
        let mut todo = List::default();
        for kind in ["lib", "arch", "script", "bindoc", "libdoc"] {
            let from = Path::new(BLIB).join(kind);
            if self.root.join(&from).is_dir() {
                todo.push(from);
                todo.push(self.destination(kind)?);
            }
        }
        let mut packlist = self.destination("arch")?.join("auto");
        packlist.extend(self.name.split('-').filter(|name| !name.is_empty()));
        todo.push("write");
        todo.push(packlist.join(".packlist"));
        self.command("install", &todo)
    }

    /// Where to install the `kind` of files. It is the same as for `Build.PL` and
    /// `Makefile.PL`, which are told about the install base in the environment.
    fn destination(&self, kind: &str) -> Result<PathBuf> {
        let config = |name: &str| self.config.get(name).map(PathBuf::from);
        let found = match &self.perl.install_base {
            Some(base) => match kind {
                "lib" => Some(base.join("lib/perl5")),
                "arch" => config("archname").map(|arch| base.join("lib/perl5").join(arch)),
                "script" => Some(base.join("bin")),
                "bindoc" => Some(base.join("man/man1")),
                _ => Some(base.join("man/man3")),
            },
            None => match kind {
                "lib" => config("installsitelib"),
                "arch" => config("installsitearch"),
                "script" => config("installsitescript").or_else(|| config("installsitebin")),
                "bindoc" => config("installsiteman1dir"),
                _ => config("installsiteman3dir"),
            },
        };
        found.with_context(|| format!("perl did not report where to install {kind} files"))
    }

    fn create_dir(&self, dir: &Path) -> Result<()> {
        fs::create_dir_all(self.root.join(dir))
            .with_context(|| format!("creating {}", dir.display()))
    }

    /// Copy a file into `blib`, and return what was in it. Like with `ExtUtils::Install`,
    /// the copy is only to be read, and to be executed if the file is, or is a `script`.
    fn stage(&self, from: &Path, to: &Path, script: bool, output: &mut String) -> Result<Vec<u8>> {
        let copy = || -> std::io::Result<Vec<u8>> {
            let source = self.root.join(from);
            let meta = fs::metadata(&source)?;
            let mut content = fs::read(&source)?;
            if script && let Some(startperl) = self.config.get("startperl") {
                content = with_shebang(content, startperl);
            }
            let target = self.root.join(to);
            if let Some(dir) = target.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&target, &content)?;
            fs::File::options()
                .write(true)
                .open(&target)?
                .set_modified(meta.modified()?)?;
            let mut permissions = meta.permissions();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let executable = script || permissions.mode() & 0o111 != 0;
                permissions.set_mode(if executable { 0o555 } else { 0o444 });
            }
            #[cfg(not(unix))]
            permissions.set_readonly(true);
            fs::set_permissions(&target, permissions)?;
            Ok(content)
        };
        output.push_str(&format!("cp {} {}\n", from.display(), to.display()));
        copy().with_context(|| format!("copying {} to {}", from.display(), to.display()))
    }

    /// The command to do `action` with what is in the `list`. That is in a file, since it
    /// can be too long for the command line.
    fn command(&self, action: &str, list: &List) -> Result<Command> {
        let path = Path::new(BLIB).join(format!(".{action}"));
        fs::write(self.root.join(&path), &list.0)
            .with_context(|| format!("writing {}", path.display()))?;
        let mut command = self.perl.perl_command();
        command.args(["-e", SCRIPT, "--", action]).arg(path);
        command.current_dir(&self.root);
        Ok(command)
    }
}

/// Whether `needle` is somewhere in `content`.
fn find(content: &[u8], needle: &[u8]) -> bool {
    content.windows(needle.len()).any(|part| part == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_version_1_is_supported() {
        for (declared, expected) in [
            ("1", Some(1.0)),
            ("1.0", Some(1.0)),
            ("\"1\"", Some(1.0)),
            ("0", Some(0.0)),
            ("2", Some(2.0)),
            ("\"1.1\"", Some(1.1)),
            ("\"yes\"", None),
            ("true", None),
            ("null", None),
            ("[1]", None),
        ] {
            let declared = serde_json::from_str(declared).unwrap();
            assert_eq!(version(&declared), expected, "{declared}");
        }
    }

    #[test]
    fn a_name_cannot_lead_elsewhere() {
        for name in ["Foo", "Foo-Bar", "libwww-perl", "Foo-Bar_2"] {
            assert!(is_plain_name(name), "{name}");
        }
        for name in [
            "", "..", "../Foo", "Foo/Bar", "Foo\\Bar", "/Foo", "Foo Bar", "-Foo",
        ] {
            assert!(!is_plain_name(name), "{name}");
        }
    }

    #[test]
    fn only_a_shebang_for_perl_is_changed() {
        let fixed =
            |text: &str| String::from_utf8(with_shebang(text.into(), "#!/opt/bin/perl")).unwrap();
        for (script, expected) in [
            ("#!perl\n1;\n", "#!/opt/bin/perl\n1;\n"),
            ("#!/usr/bin/perl -w\n1;\n", "#!/opt/bin/perl -w\n1;\n"),
            ("#! /usr/bin/perl", "#!/opt/bin/perl"),
            ("#!perl\r\n1;\r\n", "#!/opt/bin/perl\r\n1;\r\n"),
        ] {
            assert_eq!(fixed(script), expected);
        }
        for script in [
            "",
            "1;\n#!perl\n",
            "#!/bin/sh\n",
            "#!/usr/bin/env perl\n",
            "#!/usr/bin/perl5.8\n",
            "#!bin/perl\n",
        ] {
            assert_eq!(fixed(script), script);
        }
        let binary = b"#!perl \xff\n\0".to_vec();
        assert_eq!(with_shebang(binary.clone(), "#!x"), binary);
    }

    #[test]
    fn documentation_is_found_at_the_start_of_a_line() {
        assert!(contains_pod(b"1;\n=head1 NAME\n"));
        assert!(contains_pod(b"=pod"));
        assert!(!contains_pod(b"my $x\n =head1 NAME\n"));
        assert!(!contains_pod(b"=cut\n"));
        assert!(!contains_pod(b"\0\n=head1 NAME\n"));
    }

    #[test]
    #[cfg(unix)]
    fn a_module_page_is_named_after_the_module() {
        assert_eq!(module_page(Path::new("lib/Foo.pm")), "Foo");
        assert_eq!(module_page(Path::new("lib/Foo/Bar.pod")), "Foo::Bar");
    }
}
