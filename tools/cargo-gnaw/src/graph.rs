// SPDX-License-Identifier: BSD-3-Clause

// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use {
    crate::{
        cfg::target_to_gn_conditional,
        target::{CustomBuildTarget, GnTarget},
        types::*,
    },
    anyhow::{anyhow, Error},
    cargo_metadata::{DependencyKind, Metadata, Package, PackageId},
    std::collections::{HashMap, HashSet},
    std::convert::TryFrom,
};

/// Returns whether a dependency gated on `platform` can apply to any target
/// this build generates for.
///
/// A `[target.'cfg(...)'.dependencies]` edge for a platform we never build is
/// dead weight: `cfg_to_gn_conditional` already reduces such a cfg to the
/// constant `false`, so the GN target would sit inside `if (false)` and never
/// be compiled. Walking into it anyway costs more than a stray target, because
/// the walk demands build-script rules for a crate that is never built --
/// `shellexpand` reaching `redox_users` (and through it thiserror 2.x) via
/// `cfg(target_os = "redox")` is the motivating case.
///
/// Only a cfg that reduces to `false` outright is dropped. A compound
/// expression keeps its edge even if one operand is false: the superset is the
/// safe direction, matching `dep_is_active`.
fn platform_can_apply<T: std::fmt::Display>(platform: &Option<T>) -> bool {
    match platform {
        None => true,
        Some(platform) => match target_to_gn_conditional(&format!("{}", platform)) {
            Ok(conditional) => conditional != "false",
            // An unknown triple is a real gap in the cfg table, not a reason to
            // silently drop the dependency; leave it for the caller to report.
            Err(_) => true,
        },
    }
}

/// Returns whether `dep_pkg` is a dependency of `package` that Cargo would
/// actually compile given the `enabled` feature set.
///
/// `cargo metadata`'s resolve graph is a feature *superset*: a node's `deps`
/// list every optional dependency the manifest declares, whether or not an
/// enabled feature activates it (the node's `features` list, by contrast, is
/// accurate). Emitting GN deps straight from those edges makes a crate link —
/// and therefore build — dependencies Cargo never touches. smoltcp is the
/// motivating case: it declares an optional `defmt`, which drags in
/// `defmt-macros`, `thiserror` 2.x and `syn` 3.x, none of which are built.
fn dep_is_active(package: &Package, enabled: &[String], dep_pkg: &Package) -> bool {
    let mut optional_keys = Vec::new();
    for dep in &package.dependencies {
        if dep.name != dep_pkg.name {
            continue;
        }
        if !dep.optional {
            return true;
        }
        // A dependency is turned on by its rename if it has one, since that is
        // the name features refer to it by.
        optional_keys.push(dep.rename.clone().unwrap_or_else(|| dep.name.clone()));
    }
    if optional_keys.is_empty() {
        // Cargo produced an edge this package's manifest does not name. Keep it
        // rather than guess; the superset is the safe direction.
        return true;
    }
    optional_keys.iter().any(|key| {
        let dep_prefix = format!("{}/", key);
        let explicit = format!("dep:{}", key);
        enabled.iter().any(|feature| {
            // An optional dependency implicitly defines a feature of the same
            // name, so an enabled feature can be the activation by itself.
            feature == key
                || package.features.get(feature).map_or(false, |values| {
                    values.iter().any(|value| {
                        // `key/feat` activates the dependency; the weak form
                        // `key?/feat` only adds a feature to it if something
                        // else has already activated it, so it does not count.
                        value == key
                            || *value == explicit
                            || value.starts_with(&dep_prefix)
                    })
                })
        })
    })
}

pub struct GnBuildGraph<'a> {
    metadata: &'a Metadata,
    // hashset because the same target can get added multiple times
    targets: HashSet<GnTarget<'a>>,
}

impl<'a> GnBuildGraph<'a> {
    pub fn new(metadata: &'a Metadata) -> Self {
        GnBuildGraph { metadata, targets: HashSet::new() }
    }

    pub fn targets(&'a self) -> impl Iterator<Item = &'a GnTarget<'_>> {
        self.targets.iter()
    }

    pub fn find_library_target(&self, package: &str, version: &str) -> Option<&GnTarget<'_>> {
        self.targets().find(|t| match t.target_type {
            GnRustType::StaticLibrary | GnRustType::Library | GnRustType::ProcMacro => {
                t.pkg_name == package && t.version() == version
            }
            _ => false,
        })
    }

    pub fn find_binary_target(
        &self,
        package: &str,
        version: &str,
        target: &str,
    ) -> Option<&GnTarget<'_>> {
        self.targets().find(|t| match t.target_type {
            GnRustType::Binary => {
                t.pkg_name == package && t.version() == version && t.target_name == target
            }
            _ => false,
        })
    }

    /// Add a cargo package to the target list. If the dependencies
    /// are not already in the target graph, add them as well
    pub fn add_cargo_package(&mut self, cargo_pkg_id: PackageId) -> Result<(), Error> {
        let package = &self.metadata[&cargo_pkg_id];
        for node in self
            .metadata
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .filter(|node| node.id == cargo_pkg_id)
        {
            // check if this crate has a build script in it
            let mut build_script = package.targets.iter().find_map(|target| {
                if GnRustType::try_from(&target.kind).unwrap() == GnRustType::BuildScript {
                    return Some(CustomBuildTarget {
                        dependencies: vec![],
                        path: target.src_path.clone().into(),
                    });
                }
                None
            });

            let mut dependencies = HashMap::<Option<Platform>, Vec<(&'a Package, String)>>::new();

            // collect the dependency edges for this node
            for node_dep in node.deps.iter() {
                let id = &node_dep.pkg;
                if node_dep.dep_kinds.is_empty() {
                    return Err(anyhow!("Must use rustc 1.41+ to use cargo-gnaw. Needs dependency kind information."));
                }
                if !dep_is_active(package, node.features.as_slice(), &self.metadata[id]) {
                    continue;
                }
                for kinds in &node_dep.dep_kinds {
                    let kind = &kinds.kind;
                    let target = &kinds.target;
                    if !platform_can_apply(target) {
                        continue;
                    }
                    match kind {
                        DependencyKind::Normal => {
                            self.add_cargo_package(id.clone())?;
                            let platform = target.as_ref().map(|x| format!("{}", x));
                            let platform_deps = dependencies.entry(platform).or_insert(vec![]);

                            // Somehow we get duplicates of the same dependency
                            // from cargo on some targets. Filter those out
                            // here. This is technically quadratic, but that's
                            // unlikely to matter for the number of deps on a
                            // single crate.
                            if !platform_deps.iter().any(|dep| dep.1 == node_dep.name.clone()) {
                                platform_deps.push((&self.metadata[id], node_dep.name.clone()));
                            }
                        }
                        DependencyKind::Build => {
                            if let Some(ref mut build_script) = build_script {
                                build_script.dependencies.push(&self.metadata[id]);
                            }
                        }
                        DependencyKind::Development => {}
                        err => {
                            return Err(anyhow!(
                                "Don't know how to handle this kind of dependency edge: {:?}",
                                err
                            ))
                        }
                    }
                }
            }

            for rust_target in package.targets.iter() {
                let target_type = GnRustType::try_from(&rust_target.kind)?;
                match target_type {
                    GnRustType::StaticLibrary
                    | GnRustType::Library
                    | GnRustType::ProcMacro
                    | GnRustType::Binary => {
                        let gn_target = GnTarget::new(
                            &node.id,
                            &rust_target.name,
                            &package.name,
                            package.edition.as_str(),
                            rust_target.src_path.as_std_path(),
                            &package.version,
                            target_type,
                            node.features.as_slice(),
                            build_script.clone(),
                            dependencies.clone(),
                        );
                        self.targets.insert(gn_target);
                    }
                    // BuildScripts are handled as part of the targets
                    // TODO support building tests. Should integrate with whatever GN
                    // metadata collection system used by the main build.
                    GnRustType::Example
                    | GnRustType::Bench
                    | GnRustType::Test
                    | GnRustType::BuildScript => (),
                }
            }
        }
        Ok(())
    }
}
