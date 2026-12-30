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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use cpan_distribution_build::{Dependency, Perl};

use super::ephemeral::{Ephemeral, Place};
use super::installed::{Installed, Needs};
use super::satisfied;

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
    /// To configure, build and test it.
    pub build: &'a [&'a Dependency],
}

/// What something that is needed needs itself.
pub(super) struct Transitive {
    pub dep: Dependency,
    /// The release that needs it.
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
    /// The temporary distribution that each module is found in.
    providers: HashMap<String, String>,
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
        self.providers.get(&dep.module)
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
    ) -> (Vec<Transitive>, Vec<Dependency>) {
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
                provider.is_some_and(|name| !hidden.contains(name))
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
            conflicts.extend(more.cloned());
        }
        (requires, conflicts)
    }

    /// Whether the temporary `distribution`, and what else would have to be installed for good
    /// for it, can be, without breaking what is `wanted` or anything that is there already.
    fn can_keep(&self, distribution: &str, wanted: &Wanted) -> bool {
        let mut all = HashSet::from([distribution.to_string()]);
        let mut next = vec![distribution.to_string()];
        while let Some(name) = next.pop() {
            let module = self.providers.iter().find(|(_, found)| **found == name);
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
        let mut runtime = wanted.runtime.iter().map(|(dep, _)| *dep);
        if runtime.any(|dep| is_in(dep) && !satisfied(&self.combined, dep)) {
            return false;
        }
        let mut conflicts = wanted.conflicts.iter();
        if conflicts.any(|dep| is_in(dep) && satisfied(&self.combined, dep)) {
            return false;
        }
        let breaks = |needs: Rc<Needs>| {
            let mut requires = needs.requires.iter();
            let mut conflicts = needs.conflicts.iter();
            // The other version of it is replaced.
            !all.contains(&needs.distribution)
                && (requires.any(|dep| is_in(dep) && self.only_permanent(dep))
                    || conflicts.any(|dep| is_in(dep) && self.only_temporary(dep)))
        };
        !self.installed.all().into_iter().any(breaks)
    }

    /// The next thing to do for what is `wanted`. The distributions in `tried` were to be
    /// installed for good before, and those in `hidden` cannot be.
    pub fn decide(
        &self,
        wanted: &Wanted,
        tried: &HashSet<String>,
        mut hidden: BTreeSet<String>,
    ) -> Decision {
        let roots = wanted.runtime.iter().map(|(dep, _)| *dep);
        let (transitive, conflicts) = self.closure(roots, None);

        for dep in wanted.conflicts.iter().chain(&conflicts) {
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
        for needed in &transitive {
            if let Some(name) = self.provider(&needed.dep)
                && self.only_permanent(&needed.dep)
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
            if hidden.contains(name) || tried.contains(name) {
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
        let mut others: BTreeMap<&String, Vec<&Dependency>> = BTreeMap::new();
        for Transitive { dep, .. } in &transitive {
            if let Some(name) = self.provider(dep)
                && !direct.contains(name)
                && !hidden.contains(name)
                && !tried.contains(name)
            {
                others.entry(name).or_default().push(dep);
            }
        }
        let mut without = hidden;
        without.extend(others.keys().map(|name| name.to_string()));
        let (more, _) = self.closure(wanted.build.iter().copied(), Some(&without));
        let build = wanted.build.iter().copied();
        let build = build.chain(more.iter().map(|needed| &needed.dep));
        let needed = others.values().flatten().copied().chain(build);
        for dep in needed.filter(|dep| dep.module != "perl" && self.only_temporary(dep)) {
            if let Some(name) = self.provider(dep)
                && others.contains_key(name)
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
