//! What is found among what is temporary, with `--ephemeral-build-deps`, instead of what is
//! installed for good.
//!
//! Something that is built to be kept has to find the same as it will at runtime: not only
//! for what it needs itself, but for what that needs in turn, and so on. Something in between
//! can well be what tells it where a library is. This works out which of the distributions
//! that are temporary are in the way of that, and whether to install these for good too or
//! to hide them from the build.
//!
//! What something that is installed needs is in the `MYMETA.json` that `upt` and `cpanm` leave
//! next to their record of it: see [`Installed`]. Nothing is known about what was installed in
//! another way, or needs more than it says there, and so that is where this ends.

use std::collections::{BTreeSet, HashMap, HashSet};

use cpan_distribution_build::{Dependency, Perl};

use super::ephemeral::{Ephemeral, Place};
use super::installed::Installed;
use super::{format_missing, satisfied};

/// What to do about it.
pub(super) enum Decision {
    /// Install the temporary `distribution`, which has the module of `dep`, for good.
    Keep {
        distribution: String,
        dep: Dependency,
        is_required: bool,
    },
    /// Build it without finding these.
    Hide(BTreeSet<String>),
}

/// What is needed by something that is to be built and kept.
pub(super) struct Wanted<'a> {
    /// At runtime, and whether it cannot do without.
    pub runtime: &'a [(&'a Dependency, bool)],
    pub conflicts: &'a [Dependency],
    /// Also at runtime, but these are not to be installed yet.
    pub later: &'a [&'a Dependency],
    /// To configure, build and test it.
    pub build: &'a [&'a Dependency],
    pub build_conflicts: &'a [&'a Dependency],
    /// What it is installed for, and so on, which has to work with it.
    pub enclosing: &'a [Constraints],
}

/// What something that is not installed yet needs at runtime.
#[derive(Debug, Default)]
pub(super) struct Constraints {
    pub label: String,
    pub requires: Vec<Dependency>,
    pub conflicts: Vec<Dependency>,
}

/// Something that is needed, or not allowed, by something else that is needed.
pub(super) struct Transitive {
    pub dep: Dependency,
    /// The release that says so.
    pub by: String,
}

/// What is there right now, for good and not.
pub(super) struct Shadows<'a> {
    /// Finds what is installed for good.
    permanent: &'a Perl,
    /// Finds what is temporary first.
    combined: Perl,
    installed: Installed,
    temporary: Installed,
    /// The temporary distributions that have each module. It is found in the first.
    providers: HashMap<String, Vec<String>>,
}

impl<'a> Shadows<'a> {
    pub fn new(ephemeral: &Ephemeral, permanent: &'a Perl) -> Self {
        let combined = ephemeral.perl(Place::Ephemeral);
        Self {
            permanent,
            installed: Installed::new(permanent),
            temporary: Installed::in_install_base(&combined),
            providers: ephemeral.providers(),
            combined,
        }
    }

    fn provider(&self, dep: &Dependency) -> Option<&String> {
        self.providers.get(&dep.module)?.first()
    }

    /// Add those to the `hidden` ones that also have one of their modules, which would then be
    /// found instead of what is there for good.
    fn hide_others(&self, hidden: &mut BTreeSet<String>) {
        loop {
            let count = hidden.len();
            for all in self.providers.values().filter(|all| all.len() > 1) {
                if hidden.contains(&all[0]) {
                    hidden.extend(all.iter().cloned());
                }
            }
            if hidden.len() == count {
                return;
            }
        }
    }

    /// Only the temporary version of what `dep` is about is one that it allows.
    fn only_temporary(&self, dep: &Dependency) -> bool {
        satisfied(&self.combined, dep) && !satisfied(self.permanent, dep)
    }

    /// Only the version that is there for good is.
    fn only_permanent(&self, dep: &Dependency) -> bool {
        satisfied(self.permanent, dep) && !satisfied(&self.combined, dep)
    }

    /// What the `roots` need at runtime, and what that needs, and so on, with the conflicts
    /// of all that. This is for a build that does not find the `hidden` distributions, or
    /// without these, for what there is for good.
    pub fn closure<'d>(
        &self,
        roots: impl IntoIterator<Item = &'d Dependency>,
        hidden: Option<&BTreeSet<String>>,
    ) -> (Vec<Transitive>, Vec<Transitive>) {
        let (mut requires, mut conflicts) = (Vec::new(), Vec::new());
        let mut modules: Vec<String> = roots.into_iter().map(|dep| dep.module.clone()).collect();
        let mut seen: HashSet<String> = HashSet::new();
        let mut releases = HashSet::new();
        while let Some(module) = modules.pop() {
            if !seen.insert(module.clone()) {
                continue;
            }
            let is_temporary = hidden.is_some_and(|hidden| {
                let provider = self.providers.get(&module);
                provider.is_some_and(|all| !hidden.contains(&all[0]))
            });
            let needs = match is_temporary {
                true => self.temporary.needs(&module),
                false => self.installed.needs(&module),
            };
            // It has several modules.
            let Some(needs) = needs.filter(|n| releases.insert((n.label.clone(), is_temporary)))
            else {
                continue;
            };
            for dep in needs.requires.iter().filter(|dep| dep.module != "perl") {
                modules.push(dep.module.clone());
                requires.push(Transitive {
                    dep: dep.clone(),
                    by: needs.label.clone(),
                });
            }
            let more = needs.conflicts.iter().filter(|dep| dep.module != "perl");
            conflicts.extend(more.map(|dep| Transitive {
                dep: dep.clone(),
                by: needs.label.clone(),
            }));
        }
        (requires, conflicts)
    }

    fn can_keep(&self, distribution: &str, wanted: &Wanted) -> bool {
        self.obstacle(distribution, wanted).is_none()
    }

    /// Why the temporary `distribution`, and what else would have to be installed for good for
    /// it, cannot be, if so: that would break what is `wanted`, what that is for, or something
    /// that is there already.
    fn obstacle(&self, distribution: &str, wanted: &Wanted) -> Option<String> {
        let mut all = HashSet::from([distribution.to_string()]);
        let mut next = vec![distribution.to_string()];
        while let Some(name) = next.pop() {
            let module = self.providers.iter().find(|(_, found)| found[0] == name);
            let Some(needs) = module.and_then(|(module, _)| self.temporary.needs(module)) else {
                continue;
            };
            for dep in &needs.requires {
                if !satisfied(self.permanent, dep)
                    && let Some(provider) = self.provider(dep)
                    && all.insert(provider.clone())
                {
                    next.push(provider.clone());
                }
            }
        }
        let is_in = |dep: &Dependency| self.provider(dep).is_some_and(|name| all.contains(name));
        let needs = |by: &str, dep: &Dependency| {
            let dep = format_missing(std::slice::from_ref(dep));
            Some(format!("{by} needs {dep}"))
        };
        let conflicts = |by: &str, dep: &Dependency| {
            let dep = format_missing(std::slice::from_ref(dep));
            Some(format!("{by} conflicts with {dep}"))
        };
        for (dep, _) in wanted.runtime {
            if is_in(dep) && !satisfied(&self.combined, dep) {
                return needs("it", dep);
            }
        }
        for dep in wanted.conflicts {
            if is_in(dep) && satisfied(&self.combined, dep) {
                return conflicts("it", dep);
            }
        }
        for outer in wanted.enclosing {
            for dep in &outer.requires {
                if is_in(dep) && !satisfied(&self.combined, dep) {
                    return needs(&outer.label, dep);
                }
            }
            for dep in &outer.conflicts {
                if is_in(dep) && satisfied(&self.combined, dep) {
                    return conflicts(&outer.label, dep);
                }
            }
        }
        for other in self.installed.all() {
            // The other version of it is replaced.
            if all.contains(&other.distribution) {
                continue;
            }
            for dep in &other.requires {
                if is_in(dep) && self.only_permanent(dep) {
                    return needs(&other.label, dep);
                }
            }
            for dep in &other.conflicts {
                if is_in(dep) && self.only_temporary(dep) {
                    return conflicts(&other.label, dep);
                }
            }
        }
        None
    }

    /// What is wrong at runtime with what is there for good, as far as it is needed for what
    /// is `wanted`, which is called `label`, although it is not with what is temporary. This is not about what is still
    /// `to_come`.
    pub fn broken(
        &self,
        label: &str,
        wanted: &Wanted,
        to_come: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        let roots = wanted.runtime.iter().map(|(dep, _)| *dep);
        let (mut requires, conflicts) = self.closure(roots, None);
        let direct = wanted
            .runtime
            .iter()
            .filter(|(_, is_required)| *is_required);
        requires.extend(direct.map(|(dep, _)| Transitive {
            dep: (*dep).clone(),
            by: label.to_string(),
        }));
        let requires = requires.iter().filter(|n| self.only_temporary(&n.dep));
        let conflicts = conflicts.iter().filter(|n| self.only_permanent(&n.dep));
        let all = (requires.map(|n| (n, "needs"))).chain(conflicts.map(|n| (n, "conflicts with")));
        let mut out = BTreeSet::new();
        for (Transitive { dep, by }, what) in all {
            let Some(name) = self.provider(dep).filter(|name| !to_come(name)) else {
                continue;
            };
            let found = self.permanent.module(&dep.module);
            let found = match found.map(|found| found.version) {
                None => "is not installed".to_string(),
                Some(None) => "is installed as an unknown version".to_string(),
                Some(Some(version)) => format!("is installed as {version}"),
            };
            let shown = format_missing(std::slice::from_ref(dep));
            let mut line = format!("{by} {what} {shown}, which {found}");
            if let Some(why) = self.obstacle(name, wanted) {
                line += &format!(" and cannot be replaced, because {why}");
            }
            out.insert(line);
        }
        out.into_iter().collect()
    }

    /// The next thing to do for what is `wanted`. The modules in `tried` were to be
    /// installed for good before, and the distributions in `hidden` cannot be.
    pub fn decide(
        &self,
        wanted: &Wanted,
        tried: &HashSet<String>,
        mut hidden: BTreeSet<String>,
    ) -> Decision {
        let roots = wanted.runtime.iter().map(|(dep, _)| *dep);
        // One that is not there yet will be installed later.
        let later = wanted.later.iter().copied();
        let later: Vec<&Dependency> = later
            .filter(|dep| dep.module != "perl" && satisfied(self.permanent, dep))
            .collect();
        let roots = roots.chain(later.iter().copied());
        let (transitive, conflicts) = self.closure(roots, None);
        let indirect: Vec<&Dependency> = (transitive.iter().map(|needed| &needed.dep))
            .chain(later)
            .collect();
        let conflicts: Vec<&Dependency> = conflicts.iter().map(|found| &found.dep).collect();

        for dep in wanted.conflicts.iter().chain(conflicts.iter().copied()) {
            if let Some(name) = self.provider(dep)
                && satisfied(&self.combined, dep)
            {
                hidden.insert(name.clone());
            }
        }
        for (dep, _) in wanted.runtime {
            if let Some(name) = self.provider(dep)
                && !satisfied(&self.combined, dep)
            {
                hidden.insert(name.clone());
            }
        }
        for dep in &indirect {
            if let Some(name) = self.provider(dep)
                && self.only_permanent(dep)
            {
                hidden.insert(name.clone());
            }
        }

        // What it needs itself is brought up to date, if nothing speaks against that.
        let mut direct = HashSet::new();
        for (dep, is_required) in wanted.runtime {
            let Some(name) = self.provider(dep) else {
                continue;
            };
            direct.insert(name);
            if hidden.contains(name) || tried.contains(&dep.module) {
                continue;
            }
            if self.can_keep(name, wanted) {
                return Decision::Keep {
                    distribution: name.clone(),
                    dep: (*dep).clone(),
                    is_required: *is_required,
                };
            }
            hidden.insert(name.clone());
        }

        // The rest is left as it is, unless it is broken, or the build needs what is new.
        let mut others = BTreeSet::new();
        for dep in indirect.iter().chain(&conflicts) {
            if let Some(name) = self.provider(dep)
                && !direct.contains(name)
                && !hidden.contains(name)
                && !tried.contains(&dep.module)
            {
                others.insert(name.clone());
            }
        }
        let mut without = hidden;
        without.extend(others.iter().cloned());
        self.hide_others(&mut without);
        let (more, more_conflicts) = self.closure(wanted.build.iter().copied(), Some(&without));
        let needed = (indirect.into_iter())
            .chain(wanted.build.iter().copied())
            .chain(more.iter().map(|needed| &needed.dep))
            .filter(|dep| dep.module != "perl" && self.only_temporary(dep));
        let not_allowed = (conflicts.into_iter())
            .chain(wanted.build_conflicts.iter().copied())
            .chain(more_conflicts.iter().map(|found| &found.dep))
            .filter(|dep| dep.module != "perl" && self.only_permanent(dep));
        for dep in needed.chain(not_allowed) {
            if let Some(name) = self.provider(dep)
                && others.contains(name)
                && !tried.contains(&dep.module)
                && self.can_keep(name, wanted)
            {
                return Decision::Keep {
                    distribution: name.clone(),
                    dep: dep.clone(),
                    is_required: true,
                };
            }
        }
        Decision::Hide(without)
    }
}
