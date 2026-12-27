//! The prerequisites in a `cpanfile`, for `upt cpan installdeps`.
//!
//! A `cpanfile` is Perl code, so it is run, by the perl that the prerequisites are
//! for: they can depend on that. The script for it, `cpanfile.pl`, behaves like
//! `Module::CPANfile`, but needs nothing to be installed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use cpan_distribution_build::{Dependencies, Dependency, Perl, PhaseDependencies};

const SCRIPT: &str = include_str!("cpanfile.pl");

/// What a `cpanfile` says.
#[derive(Debug, Default)]
pub(super) struct Cpanfile {
    pub prereqs: Dependencies,
    /// Those that are to come from somewhere else than CPAN, or from a certain release
    /// there, which is not supported. They are not in `prereqs`.
    pub elsewhere: Dependencies,
    /// The options that say so, such as `git`, for each module in `elsewhere`.
    pub options: BTreeMap<String, BTreeSet<String>>,
    /// The version of the perl that ran it, as in `$]`.
    pub perl_version: String,
    /// What is in there but not taken into account.
    pub warnings: Vec<String>,
}

/// Whether a file is a `cpanfile`, going by its name: `cpanfile`, or e.g.
/// `cpanfile.dev` or `dev.cpanfile`. Nothing else is to be run by accident.
pub(super) fn is_cpanfile(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name == "cpanfile" || name.starts_with("cpanfile.") || name.ends_with(".cpanfile")
        })
}

/// The command to run the `cpanfile` at the absolute `path`, in its directory. What is
/// in it goes to the file `records`, for [`read`].
pub(super) fn command(perl: &Perl, path: &Path, records: &Path) -> Command {
    let dir = path.parent().unwrap_or(path);
    let mut command = perl.clone().with_current_dir(dir).perl_command();
    command
        .args(["-e", SCRIPT])
        .args([path, records])
        .stdin(Stdio::null());
    command
}

/// Read, and remove, the file `records` that [`command`] left.
pub(super) fn read(records: &Path) -> Result<Cpanfile> {
    let text = match fs::read_to_string(records) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("reading {}", records.display())),
    };
    let _ = fs::remove_file(records);
    parse(&text)
}

/// The version of a prerequisite, and the names of its options.
type Prereq = (String, BTreeSet<String>);

/// Read what the script writes.
fn parse(records: &str) -> Result<Cpanfile> {
    let mut found = Cpanfile::default();
    // By phase and relation. The last one for a module counts.
    let mut prereqs: BTreeMap<(String, String), BTreeMap<String, Prereq>> = BTreeMap::new();
    let mut features = BTreeSet::new();
    let mut done = false;
    for line in records.lines() {
        let fields: Vec<String> = line
            .split(' ')
            .map(|field| unhex(field).context("unexpected output from perl"))
            .collect::<Result<_>>()?;
        let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
        match fields[..] {
            ["perl", version] => found.perl_version = version.to_string(),
            ["prereq", phase, relation, module, version] => {
                if let Some(bad) = crate::dist::invalid_version_clause(version) {
                    bail!("the version {version:?} for {module} is not valid, at {bad:?}");
                }
                prereqs
                    .entry((phase.to_string(), relation.to_string()))
                    .or_default()
                    .insert(module.to_string(), (version.to_string(), BTreeSet::new()));
            }
            ["feature", name] => {
                features.insert(name.to_string());
            }
            // Of the last prerequisite.
            ["option", phase, relation, module, name] => {
                prereqs
                    .get_mut(&(phase.to_string(), relation.to_string()))
                    .and_then(|modules| modules.get_mut(module))
                    .context("unexpected output from perl")?
                    .1
                    .insert(name.to_string());
            }
            ["mirror", url] => found.warnings.push(format!("the mirror {url} is ignored")),
            ["error", error] => bail!("{}", error.trim_end()),
            ["done"] => done = true,
            _ => bail!("unexpected output from perl"),
        }
    }
    if !done {
        bail!("it ended perl before its end");
    }

    for ((phase, relation), modules) in prereqs {
        if group(&mut found.prereqs, &phase, &relation).is_none() {
            let warning = format!("the prerequisites for the unknown phase `{phase}` are ignored");
            if !found.warnings.contains(&warning) {
                found.warnings.push(warning);
            }
            continue;
        }
        for (module, (version, options)) in modules {
            // Nothing is to be installed for a conflict.
            let tree = if options.is_empty() || relation == "conflicts" {
                &mut found.prereqs
            } else {
                let all = found.options.entry(module.clone()).or_default();
                all.extend(options);
                &mut found.elsewhere
            };
            group(tree, &phase, &relation)
                .expect("the phase is known")
                .push(Dependency { module, version });
        }
    }
    if !features.is_empty() {
        let names: Vec<String> = features.into_iter().collect();
        found.warnings.push(format!(
            "the prerequisites of optional features are not installed: {}",
            names.join(", ")
        ));
    }
    Ok(found)
}

/// The part of `tree` for a phase and relation, if there is such a phase.
fn group<'a>(
    tree: &'a mut Dependencies,
    phase: &str,
    relation: &str,
) -> Option<&'a mut Vec<Dependency>> {
    let phase = match phase {
        "configure" => &mut tree.configure,
        "build" => &mut tree.build,
        "test" => &mut tree.test,
        "runtime" => &mut tree.runtime,
        "develop" => &mut tree.develop,
        _ => return None,
    };
    Some(match relation {
        "requires" => &mut phase.requires,
        "recommends" => &mut phase.recommends,
        "suggests" => &mut phase.suggests,
        _ => &mut phase.conflicts,
    })
}

fn unhex(field: &str) -> Option<String> {
    if !field.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = field
        .as_bytes()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect();
    Some(String::from_utf8_lossy(&bytes?).into_owned())
}

/// Add what is in `more` to `tree`. A module that is in both is there twice then, and
/// has to satisfy both.
pub(super) fn merge(tree: &mut Dependencies, more: &Dependencies) {
    fn phase(to: &mut PhaseDependencies, from: &PhaseDependencies) {
        to.requires.extend_from_slice(&from.requires);
        to.recommends.extend_from_slice(&from.recommends);
        to.suggests.extend_from_slice(&from.suggests);
        to.conflicts.extend_from_slice(&from.conflicts);
    }
    phase(&mut tree.configure, &more.configure);
    phase(&mut tree.build, &more.build);
    phase(&mut tree.test, &more.test);
    phase(&mut tree.runtime, &more.runtime);
    phase(&mut tree.develop, &more.develop);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A directory with a `cpanfile`, deleted when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str, text: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("upt-cpanfile-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cpanfile"), text).unwrap();
            Dir(dir)
        }

        /// What is in it, and what it printed.
        fn evaluate(&self) -> (Result<Cpanfile>, String) {
            let records = self.0.join("records");
            let out = command(&Perl::with_perl("perl"), &self.0.join("cpanfile"), &records)
                .output()
                .unwrap();
            let found = read(&records);
            assert!(!records.exists());
            let text = [out.stdout, out.stderr].concat();
            (found, String::from_utf8(text).unwrap())
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn no_perl() -> bool {
        Command::new("perl").arg("-v").output().is_err()
    }

    /// Everything in the tree, one `phase relation module version` each.
    fn list(tree: &Dependencies) -> Vec<String> {
        let mut out = Vec::new();
        for (phase, group) in [
            ("build", &tree.build),
            ("configure", &tree.configure),
            ("develop", &tree.develop),
            ("runtime", &tree.runtime),
            ("test", &tree.test),
        ] {
            for (relation, deps) in [
                ("conflicts", &group.conflicts),
                ("recommends", &group.recommends),
                ("requires", &group.requires),
                ("suggests", &group.suggests),
            ] {
                for dep in deps {
                    out.push(format!("{phase} {relation} {} {}", dep.module, dep.version));
                }
            }
        }
        out
    }

    const FULL: &str = r#"
use strict;
print "noise\n";
requires 'perl', '5.008001';
requires 'A::Any';
requires 'A::Min', '1.10';
requires 'A::Twice', 1;
requires 'A::Twice', 2;
requires 'A::Range', '>= 1.0, < 2.0, != 1.5';
requires 'A::VString', v1.2.3;
recommends 'A::Rec', '0.5';
suggests 'A::Sug';
conflicts 'A::Con', '< 1.0';
requires 'A::Old' if $] < 5.006;
requires "A::Loop$_" for 1 .. 2;
on configure => sub { requires 'C::On' };
on 'build' => sub { requires 'B::On'; };
on 'test' => sub { requires 'T::On', '== 0.98'; recommends 'T::Rec' };
on 'develop' => sub { requires 'D::On' };
configure_requires 'C::Short', '1';
build_requires 'B::Short';
test_requires 'T::Short', '2';
author_requires 'D::Short';
requires 'R::Last';
feature 'sqlite', 'SQLite support' => sub {
    requires 'F::SQLite';
    on test => sub { requires 'F::Test' };
};
feature short => sub { requires 'F::Short' };
"#;

    #[test]
    fn all_of_the_syntax_is_understood() {
        if no_perl() {
            return;
        }
        let dir = Dir::new("full", FULL);
        let (found, output) = dir.evaluate();
        assert_eq!(output, "noise\n");
        let found = found.unwrap();
        let expected = "\
build requires B::On 0
build requires B::Short 0
configure requires C::On 0
configure requires C::Short 1
develop requires D::On 0
develop requires D::Short 0
runtime conflicts A::Con < 1.0
runtime recommends A::Rec 0.5
runtime requires A::Any 0
runtime requires A::Loop1 0
runtime requires A::Loop2 0
runtime requires A::Min 1.10
runtime requires A::Range >= 1.0, < 2.0, != 1.5
runtime requires A::Twice 2
runtime requires A::VString v1.2.3
runtime requires R::Last 0
runtime requires perl 5.008001
runtime suggests A::Sug 0
test recommends T::Rec 0
test requires T::On == 0.98
test requires T::Short 2";
        let found_list = list(&found.prereqs);
        assert_eq!(found_list.join("\n"), expected);
        assert_eq!(
            found.warnings,
            ["the prerequisites of optional features are not installed: short, sqlite"]
        );
        assert!(found.perl_version.starts_with("5."));

        // The same as the original has, if that is there.
        let script = r#"
            use Module::CPANfile;
            open my $out, '>&STDOUT'; open STDOUT, '>&STDERR';
            my $p = Module::CPANfile->load(shift)->{_prereqs};
            my $s = $p->can('specs') ? $p->specs : exit 1;
            for my $phase (keys %$s) { for my $rel (keys %{$s->{$phase}}) {
                for my $m (keys %{$s->{$phase}{$rel}}) {
                    my $v = $s->{$phase}{$rel}{$m};
                    $v = sprintf 'v%vd', $v if $m eq 'A::VString';
                    print {$out} "$phase $rel $m $v\n";
                }
            } }"#;
        let out = Command::new("perl")
            .args(["-e", script])
            .arg(dir.0.join("cpanfile"))
            .output()
            .unwrap();
        if out.status.success() {
            let text = String::from_utf8(out.stdout).unwrap();
            let mut original: Vec<&str> = text.lines().collect();
            original.sort_unstable();
            assert_eq!(original, found_list);
        } else {
            eprintln!("not compared with Module::CPANfile, which is not installed");
        }
    }

    #[test]
    fn what_is_not_supported_is_said() {
        if no_perl() {
            return;
        }
        let text = "mirror 'http://example.com/';\n\
                    requires 'A', '1';\n\
                    on tset => sub { requires 'B' };\n__END__\nnot perl\n";
        let found = Dir::new("ignored", text).evaluate().0.unwrap();
        assert_eq!(list(&found.prereqs), ["runtime requires A 1"]);
        assert_eq!(
            found.warnings,
            [
                "the mirror http://example.com/ is ignored",
                "the prerequisites for the unknown phase `tset` are ignored",
            ]
            .map(String::from)
            .to_vec()
        );
        let empty = Dir::new("empty", "").evaluate().0.unwrap();
        assert!(list(&empty.prereqs).is_empty() && empty.warnings.is_empty());
    }

    #[test]
    fn what_comes_from_elsewhere_is_kept_apart() {
        if no_perl() {
            return;
        }
        let text = "requires 'A', '1', git => 'git://example.com/a.git', ref => 'x';\n\
                    requires 'B', dist => 'ME/B-1.tar.gz';\n\
                    requires 'C', url => 'http://example.com/C-1.tar.gz';\n\
                    requires 'C', '2';\n\
                    conflicts 'D', '3', git => 'x';\n\
                    on test => sub { recommends 'B', '4', mirror => 'x' };\n";
        let found = Dir::new("elsewhere", text).evaluate().0.unwrap();
        // The last one counts, and that has no option.
        let here = ["runtime conflicts D 3", "runtime requires C 2"];
        assert_eq!(list(&found.prereqs), here);
        let elsewhere = [
            "runtime requires A 1",
            "runtime requires B 0",
            "test recommends B 4",
        ];
        assert_eq!(list(&found.elsewhere), elsewhere);
        let options = [("A", vec!["git", "ref"]), ("B", vec!["dist", "mirror"])];
        let options = options.map(|(module, names)| {
            let names = names.into_iter().map(String::from).collect();
            (module.to_string(), names)
        });
        assert_eq!(found.options, BTreeMap::from(options));
    }

    #[test]
    fn what_is_wrong_is_an_error() {
        if no_perl() {
            return;
        }
        for (tag, text, expected) in [
            ("syntax", "\nrequires 'A' 'B';\n", "line 2"),
            ("die", "die 'no such thing';", "no such thing"),
            ("unknown", "require_it('A');", "require_it"),
            ("exit", "requires 'A'; exit 0;", "before its end"),
            ("version", "requires 'A', '>= 1, ~> 2';", "\"~> 2\""),
            ("osname", "osname 'MSWin32';", "osname is not supported"),
        ] {
            let dir = Dir::new(tag, text);
            let err = format!("{:#}", dir.evaluate().0.unwrap_err());
            assert!(err.contains(expected), "{tag}: {err}");
        }
    }

    #[test]
    fn only_some_names_are_for_a_cpanfile() {
        for yes in ["cpanfile", "/a/cpanfile", "a/cpanfile.dev", "dev.cpanfile"] {
            assert!(is_cpanfile(Path::new(yes)), "{yes}");
        }
        for no in ["cpanfiles", "Makefile.PL", "cpanfile/x.tar.gz", "/", ".."] {
            assert!(!is_cpanfile(Path::new(no)), "{no}");
        }
    }
}
