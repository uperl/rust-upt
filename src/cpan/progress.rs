//! What a run has done so far, by release.
//!
//! An index can refer to several releases of a distribution: a module that later releases
//! dropped is still in the last one that had it. So these are told apart by their archive,
//! and each is installed once. But the older one can also have other modules, and replace
//! newer ones with these. What a release has installed is therefore remembered as well, to
//! tell whether it is still there. If something needs what was replaced, the release that has
//! it is installed again.
//!
//! What counts in the end is the version that perl finds. That need not be the one that was
//! installed last, if they are in different directories.
//!
//! That can go in circles, if two releases both have two modules, and each has the only good
//! version of one. So there is a [limit](MAX_BUILDS), and what was asked for is checked at the
//! end: see [`Progress::problems`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

use anyhow::{Result, bail};
use cpan_distribution_build::{Dependency, Perl};

use super::ephemeral::Place;
use super::installed;
use super::{Goal, Resolved, format_missing, satisfied};
use crate::dist::{compare_versions, same_version, version_satisfies};

/// How often a release is built for the same purpose, at most.
const MAX_BUILDS: usize = 4;

/// The modules of a release, with their versions if they have one.
pub(super) type Modules = BTreeMap<String, Option<String>>;

/// The ID of a release, or the path of something local, what it is built for, and where it is
/// installed.
type Key = (String, Goal, Place);

/// How the build of a release went.
#[derive(Debug, Clone)]
enum State {
    Started,
    Done,
    Failed {
        why: String,
        /// It did without something that was itself being built. That can be there next time.
        is_incomplete: bool,
    },
}

/// When to build a release again that was built before.
#[derive(Debug, Clone, Copy)]
pub(super) enum Again<'a> {
    Never,
    /// If this module of it was replaced since then.
    IfReplaced(&'a str),
    Always,
}

/// Something that was installed.
struct Provision {
    id: String,
    label: String,
    place: Place,
    modules: Modules,
}

/// What a SPEC is to have installed.
struct Expected {
    id: String,
    label: String,
    /// The release, if it can be installed again. That is not so for a directory or archive.
    release: Option<Resolved>,
    modules: Modules,
}

/// What something that was installed needs.
struct Need {
    label: String,
    dep: Dependency,
    /// Whether perl found that by then.
    was_met: bool,
    /// How much was installed by then.
    after: usize,
}

/// Something that was right before, and is not anymore.
pub(super) struct Problem {
    pub what: String,
    pub fix: Option<Fix>,
}

/// What to install again because of that.
#[derive(Debug, Clone)]
pub(super) enum Fix {
    Release(Resolved),
    Module(Dependency),
}

#[derive(Default)]
pub(super) struct Progress {
    /// With how often it was built.
    states: Mutex<HashMap<Key, (State, usize)>>,
    /// In the order they were installed.
    provisions: Mutex<Vec<Provision>>,
    expected: Mutex<Vec<Expected>>,
    needs: Mutex<Vec<Need>>,
}

impl Progress {
    /// Whether to build `id` for `goal` now, which is then taken for started. It is an error
    /// if that failed before, or was done too often.
    pub fn begin(&self, id: &str, goal: Goal, place: Place, again: Again) -> Result<bool> {
        // What was installed for good is found by all, but not the other way around.
        if place == Place::Ephemeral
            && self.is_done(id, goal, Place::Permanent)
            && !self.is_wanted_again(id, goal, Place::Permanent, again)
        {
            return Ok(false);
        }
        let is_wanted_again = self.is_wanted_again(id, goal, place, again);
        let mut states = self.states.lock().unwrap();
        let key = (id.to_string(), goal, place);
        let (state, count) = states.entry(key).or_insert((State::Started, 0));
        match state {
            _ if *count == 0 => {}
            State::Started => return Ok(false),
            State::Done if !is_wanted_again => return Ok(false),
            State::Failed { why, is_incomplete } if !*is_incomplete => {
                bail!("this failed before in this run: {why}")
            }
            _ => {}
        }
        if *count == MAX_BUILDS {
            bail!("this was built {count} times, and another release always replaces it");
        }
        *count += 1;
        *state = State::Started;
        Ok(true)
    }

    /// How that went.
    pub fn finish(&self, id: &str, goal: Goal, place: Place, result: &Result<()>, left_out: bool) {
        let new = match result {
            Ok(()) => State::Done,
            Err(err) => State::Failed {
                why: format!("{err:#}"),
                is_incomplete: left_out,
            },
        };
        let mut states = self.states.lock().unwrap();
        if let Some((state, _)) = states.get_mut(&(id.to_string(), goal, place)) {
            *state = new;
        }
    }

    pub fn is_done(&self, id: &str, goal: Goal, place: Place) -> bool {
        let states = self.states.lock().unwrap();
        let state = states.get(&(id.to_string(), goal, place));
        matches!(state, Some((State::Done, _)))
    }

    fn is_wanted_again(&self, id: &str, goal: Goal, place: Place, again: Again) -> bool {
        match again {
            Again::Never => false,
            Again::Always => true,
            Again::IfReplaced(_) if goal != Goal::Install => false,
            Again::IfReplaced(module) => {
                let all = self.provisions.lock().unwrap();
                let mut its = all.iter().rev().filter(|p| p.id == id && p.place == place);
                let Some(version) = its.find_map(|p| p.modules.get(module)) else {
                    return false;
                };
                let last = last_provider(&all, module, place);
                last.is_some_and(|p| p.id != id && !is_same(version, &p.modules[module]))
            }
        }
    }

    /// Take note of the `modules` that `id` has installed in `place`.
    pub fn installed(&self, id: &str, label: &str, place: Place, modules: Modules) {
        self.provisions.lock().unwrap().push(Provision {
            id: id.to_string(),
            label: label.to_string(),
            place,
            modules,
        });
    }

    /// The modules that `id` has installed for good.
    pub fn modules(&self, id: &str) -> Modules {
        let all = self.provisions.lock().unwrap();
        let mut its = all.iter().rev();
        its.find(|p| p.id == id && p.place == Place::Permanent)
            .map_or_else(Modules::new, |p| p.modules.clone())
    }

    /// The release that the last installed copy of `module` in `place` is from, if it was this
    /// run that installed it.
    pub fn provider(&self, module: &str, place: Place) -> Option<String> {
        let all = self.provisions.lock().unwrap();
        last_provider(&all, module, place).map(|p| p.label.clone())
    }

    /// At the end, there have to be these `modules`, for a SPEC that is there now. The `release`
    /// is what can be installed again for that, and otherwise `id` is the path of something
    /// local.
    pub fn expect(&self, id: &str, label: &str, release: Option<Resolved>, modules: Modules) {
        self.expected.lock().unwrap().push(Expected {
            id: id.to_string(),
            label: label.to_string(),
            release,
            modules,
        });
    }

    /// At the end, what `label` needs has to be there, if it is now, or if it is only this run
    /// that is in the way.
    pub fn need<'a>(
        &self,
        label: &str,
        perl: &Perl,
        deps: impl IntoIterator<Item = &'a Dependency>,
    ) {
        let perl = installed::as_searched(perl);
        let after = self.provisions.lock().unwrap().len();
        for dep in deps.into_iter().filter(|dep| dep.module != "perl") {
            self.needs.lock().unwrap().push(Need {
                label: label.to_string(),
                dep: dep.clone(),
                was_met: satisfied(&perl, dep),
                after,
            });
        }
    }

    /// What was [expected](Self::expect) or [needed](Self::need), and is not what `perl` finds
    /// anymore. This is only about modules that this run has installed from something else as
    /// well: if perl does not find what is installed for another reason, that is not new.
    pub fn problems(&self, perl: &Perl) -> Vec<Problem> {
        let as_configured = perl;
        let perl = installed::as_searched(perl);
        let mut problems = Vec::new();
        let expected = self.expected.lock().unwrap();
        let all = self.provisions.lock().unwrap();
        // What there is instead, and why.
        let instead = |module: &str| {
            let last = last_provider(&all, module, Place::Permanent);
            let Some(found) = perl.module(module) else {
                return "is gone".to_string();
            };
            match last {
                Some(last) if is_same(&last.modules[module], &found.version) => {
                    format!(
                        "was replaced with {} from {}",
                        show(&found.version),
                        last.label
                    )
                }
                _ => format!(
                    "is not found, but {} in {}",
                    show(&found.version),
                    found.path.display()
                ),
            }
        };
        for (n, wanted) in expected.iter().enumerate() {
            for (module, version) in &wanted.modules {
                // For a directory or archive, this is the only way to tell which one is meant,
                // if there are several.
                let is_overruled = wanted.release.is_none()
                    && expected[n + 1..]
                        .iter()
                        .any(|e| e.modules.contains_key(module));
                let is_in_other = all.iter().any(|p| {
                    p.place == Place::Permanent
                        && p.id != wanted.id
                        && p.modules.contains_key(module)
                });
                if is_overruled || !is_in_other {
                    continue;
                }
                // A newer one will do.
                let found = perl.module(module);
                if found.is_some_and(|found| !is_older(&found.version, version)) {
                    continue;
                }
                problems.push(Problem {
                    what: format!(
                        "{module} {} from {} {}",
                        show(version),
                        wanted.label,
                        instead(module)
                    ),
                    fix: wanted.release.clone().map(Fix::Release),
                });
                break;
            }
        }
        for need in self.needs.lock().unwrap().iter() {
            let module = &need.dep.module;
            if satisfied(&perl, &need.dep) {
                continue;
            }
            let is_caused_here = if need.was_met {
                last_provider(&all[need.after..], module, Place::Permanent).is_some()
            } else {
                // There is a good one, but what this run has installed is found first. If there
                // is none at all, that is for what needs it to complain about.
                let its = all.iter().filter(|p| p.place == Place::Permanent);
                let versions: Vec<_> = its.filter_map(|p| p.modules.get(module)).collect();
                let found = perl.module(module).map(|found| found.version);
                let is_good = |version: &&Option<String>| {
                    version_satisfies(&need.dep.version, version.as_deref().unwrap_or_default())
                };
                found.is_some_and(|found| versions.iter().any(|v| is_same(v, &found)))
                    && (satisfied(as_configured, &need.dep) || versions.iter().any(is_good))
            };
            if !is_caused_here {
                continue;
            }
            problems.push(Problem {
                what: format!(
                    "{} needs {}, which {}",
                    need.label,
                    format_missing(std::slice::from_ref(&need.dep)),
                    instead(module)
                ),
                fix: Some(Fix::Module(need.dep.clone())),
            });
        }
        let mut seen = BTreeSet::new();
        problems.retain(|problem| seen.insert(problem.what.clone()));
        problems
    }
}

fn last_provider<'a>(all: &'a [Provision], module: &str, place: Place) -> Option<&'a Provision> {
    let mut all = all.iter().rev().filter(|p| p.place == place);
    all.find(|p| p.modules.contains_key(module))
}

fn is_same(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_version(a, b),
        (a, b) => a == b,
    }
}

/// Whether `a` is an older version than `b`. One without a version is.
fn is_older(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => compare_versions(a, b).is_lt(),
        (a, b) => a.is_none() && b.is_some(),
    }
}

fn show(version: &Option<String>) -> &str {
    version.as_deref().unwrap_or("without a version")
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::Again::{Always, IfReplaced, Never};
    use super::Place::{Ephemeral, Permanent};
    use super::*;

    fn modules(all: &[(&str, &str)]) -> Modules {
        let all = all.iter();
        all.map(|(m, v)| (m.to_string(), Some(v.to_string())))
            .collect()
    }

    #[test]
    fn a_release_is_built_once_for_each_purpose() {
        let progress = Progress::default();
        let begin = |id, goal, place, again| progress.begin(id, goal, place, again).unwrap();
        let done = |id, goal, place| progress.finish(id, goal, place, &Ok(()), false);
        assert!(begin("A-1", Goal::Install, Permanent, Never));
        // A cycle.
        assert!(!begin("A-1", Goal::Install, Permanent, Always));
        done("A-1", Goal::Install, Permanent);
        assert!(!begin("A-1", Goal::Install, Permanent, Never));
        assert!(!begin("A-1", Goal::Install, Ephemeral, Never));
        assert!(begin("A-2", Goal::Install, Permanent, Never));
        assert!(begin("A-1", Goal::Test, Permanent, Never));
        // This one is not found by all.
        assert!(begin("B-1", Goal::Install, Ephemeral, Never));
        done("B-1", Goal::Install, Ephemeral);
        assert!(begin("B-1", Goal::Install, Permanent, Never));
    }

    #[test]
    fn what_was_replaced_is_installed_again_but_not_forever() {
        let progress = Progress::default();
        let install = |id: &str, again, all: &[(&str, &str)]| {
            let is_new = progress.begin(id, Goal::Install, Permanent, again)?;
            if is_new {
                progress.installed(id, id, Permanent, modules(all));
                progress.finish(id, Goal::Install, Permanent, &Ok(()), false);
            }
            anyhow::Ok(is_new)
        };
        let old = [("Cat", "1"), ("Dog", "1"), ("Cow", "1")];
        let new = [("Dog", "2"), ("Cow", "1.0")];
        assert!(install("new", Never, &new).unwrap());
        assert!(!install("new", IfReplaced("Dog"), &new).unwrap());
        assert!(install("old", Never, &old).unwrap());
        // This is as good, and that was never in there.
        assert!(!install("new", IfReplaced("Cow"), &new).unwrap());
        assert!(!install("new", IfReplaced("Cat"), &new).unwrap());
        for _ in 0..3 {
            assert!(install("new", IfReplaced("Dog"), &new).unwrap());
            install("old", IfReplaced("Dog"), &old).unwrap();
        }
        let err = install("new", IfReplaced("Dog"), &new).unwrap_err();
        assert!(
            err.to_string()
                .contains("another release always replaces it")
        );
    }

    #[test]
    fn a_failure_is_not_a_success() {
        let progress = Progress::default();
        let begin = |id| progress.begin(id, Goal::Install, Permanent, Never);
        for (id, left_out) in [("A", false), ("B", true)] {
            assert!(begin(id).unwrap());
            let result = Err(anyhow!("the reason"));
            progress.finish(id, Goal::Install, Permanent, &result, left_out);
            assert!(!progress.is_done(id, Goal::Install, Permanent));
        }
        assert!(begin("A").unwrap_err().to_string().contains("the reason"));
        // What it did without can be there by now.
        assert!(begin("B").unwrap());
    }

    /// Two authors can have a release by the same name.
    #[test]
    fn what_replaced_something_is_not_told_by_its_label() {
        let base = std::env::temp_dir().join(format!("upt-progress-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let perl = Perl::with_perl("/nonexistent/perl").with_lib([&base]);
        let progress = Progress::default();
        let install = |id: &str, version: &str| {
            let text = format!("package Dog;\nour $VERSION = '{version}';\n1;\n");
            std::fs::write(base.join("Dog.pm"), text).unwrap();
            progress.installed(id, "Foo-1.00", Permanent, modules(&[("Dog", version)]));
        };
        install("A/AA/AAA/Foo-1.00.tar.gz", "2");
        let dep = Dependency {
            module: "Dog".to_string(),
            version: "2".to_string(),
        };
        progress.need("Walk-1.00", &perl, [&dep]);
        assert!(progress.problems(&perl).is_empty());
        install("B/BB/BBB/Foo-1.00.tar.gz", "1");
        let problems = progress.problems(&perl);
        assert_eq!(problems.len(), 1);
        let what = "Walk-1.00 needs Dog (2), which was replaced with 1 from Foo-1.00";
        assert_eq!(problems[0].what, what);
        install("A/AA/AAA/Foo-1.00.tar.gz", "2");
        assert!(progress.problems(&perl).is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
