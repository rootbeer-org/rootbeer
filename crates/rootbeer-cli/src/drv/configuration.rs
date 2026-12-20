use super::cache::{self, Signed};
use super::github;
use super::install::{self, LazyIndex, Source, Wanted};
use super::local;
use super::profile::{
    applications, check_apps, current, directory, install_apps, is_same, located, profile_error,
    switch,
};
use super::this_platform;
use rootbeer_core::env::{profiles, DEFAULT};
use rootbeer_core::package::PackageRequest;
use rootbeer_core::PackageLockOptions;
use rootbeer_drv::{output_path, Platform};
use rootbeer_profile::{
    Changed, Error, Generation, Lock, Locked, Member, Overrides, Profile, Release, Removal,
};
use rootbeer_store::Store;
use rootbeer_trust::Package;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

type Requests = BTreeMap<String, Wanted>;

pub(crate) struct Configured {
    /// Whether apps need installing once the rest of the configuration runs.
    pub(crate) should_install_apps: bool,
}

/// Installs what the configuration asks for from the signed index, GitHub
/// releases, and the local catalog into `default`. A name the catalog defines
/// comes from its recipe.
pub(crate) fn configure(
    packages: Vec<(PackageRequest, Overrides)>,
    catalog: Option<&Path>,
    script_dir: &Path,
    flags: &PackageLockOptions,
    source: &Source,
) -> Result<Configured, String> {
    let (mut requests, overrides) = requests(packages)?;
    let path = script_dir.join("rootbeer.lock");
    let existing = read(&path, flags.is_locked)?;
    let platform = this_platform()?;
    let name = platform.to_string();
    let evaluated = match catalog {
        // A machine sharing the configuration may not have the checkout.
        Some(root) if !root.exists() => {
            eprintln!(
                "warning: {} doesn't exist. Installing its packages from the index instead",
                root.display()
            );
            None
        }
        Some(root) => local::shadow(&mut requests, root, platform)?,
        None => None,
    };

    let mut lock = existing.clone().unwrap_or_default();
    lock.retain(&name, |package| requests.contains_key(package));
    let mut kept = reconcile(&lock, &name, &requests, flags).map_err(|error| match error {
        Stale::Missing(package) => format!(
            "{package} isn't locked for {name} in {}. Run without --locked to add it",
            path.display()
        ),
        Stale::Moved(package, version) => format!(
            "{package}@{version} in {} doesn't match the configuration. Run without \
             --locked to update it",
            path.display()
        ),
    })?;

    if flags.is_locked && existing.unwrap_or_default() != lock {
        return Err(format!(
            "{} is out of date. Run without --locked to update it",
            path.display()
        ));
    }

    // Nothing asked for and nothing installed before, so no directory yet.
    let has_profile = !requests.is_empty() || fs::symlink_metadata(profiles()).is_ok();
    if !has_profile {
        if !flags.is_locked && path.exists() {
            lock.write(&path).map_err(profile_error)?;
        }

        return Ok(Configured {
            should_install_apps: false,
        });
    }

    let (mut store, is_root) = install::open_store()?;
    let _held = store.hold().map_err(|error| error.to_string())?;
    let cache = source.cache();
    let is_index_open = Cell::new(false);
    let index = LazyIndex::new(source);
    let mut signed = Signed::new(|package| {
        if flags.is_offline {
            return Err(format!(
                "{package} needs the signed index. Run without --offline"
            ));
        }

        let index = index.get()?;
        is_index_open.set(true);
        index.package(package).map_err(|error| error.to_string())
    });

    let mut resolved = BTreeMap::new();
    for (package, wanted) in &requests {
        if kept.contains_key(package) {
            continue;
        }

        let locked = match wanted {
            Wanted::Index(version) => {
                // The lock and profile record what the configuration names,
                // so an alias would change with the index.
                let entry = match signed.package(package) {
                    Ok(entry) => entry,
                    Err(error) if is_index_open.get() => {
                        return Err(alias(&index, package).unwrap_or(error));
                    }
                    Err(error) => return Err(error),
                };

                let asked = version.as_deref();
                let (version, output) = install::select(entry, asked, platform)?;
                Locked {
                    pin: install::line(asked, &version),
                    version,
                    key: output.key.clone(),
                    manifest: Some(output.manifest.clone()),
                    release: None,
                    is_local: false,
                    bins: output.bins.clone(),
                    apps: output.apps.clone(),
                    app_settings: output.app_settings.clone(),
                    extra: BTreeMap::new(),
                }
            }
            Wanted::Release(_) if flags.is_offline => {
                return Err(format!(
                    "{package} needs GitHub's release API. Run without --offline"
                ));
            }
            Wanted::Release(request) => {
                let previous = existing_release(&lock, package, &name);
                let resolved =
                    github::resolve(&mut store, is_root, package, request, platform, previous)?;
                Locked {
                    version: resolved.version,
                    key: resolved.key,
                    manifest: None,
                    bins: resolved.release.paths.keys().cloned().collect(),
                    release: Some(resolved.release),
                    is_local: false,
                    apps: BTreeMap::new(),
                    app_settings: BTreeMap::new(),
                    pin: None,
                    extra: BTreeMap::new(),
                }
            }
            Wanted::Local { .. } => {
                let (target, built) =
                    local_evaluated(evaluated.as_ref(), package)?.package(package)?;
                Locked {
                    version: target.version.clone(),
                    key: built.build.clone(),
                    manifest: None,
                    release: None,
                    is_local: true,
                    bins: built.metadata.bins.clone(),
                    apps: built.metadata.apps.clone(),
                    app_settings: built.metadata.app_settings.clone(),
                    pin: None,
                    extra: BTreeMap::new(),
                }
            }
        };
        resolved.insert(package.clone(), locked);
    }

    if is_index_open.get() {
        for (package, locked) in &mut kept {
            if locked.manifest.is_none() {
                continue;
            }

            verify(signed.package(package)?, locked, platform)?;
        }
    }

    let profile = Profile::open(&directory(true)?, DEFAULT).map_err(profile_error)?;
    let current = current(&profile)?;
    let overrides_of = |package: &str| overrides.get(package).copied().unwrap_or_default();
    for (package, locked) in kept.iter().chain(&resolved) {
        overrides_of(package)
            .check(package, &locked.apps, &locked.app_settings)
            .map_err(profile_error)?;
    }

    if let Some(applications) = applications() {
        let apps = kept.iter().chain(&resolved).flat_map(|(package, locked)| {
            located(&locked.apps, &locked.app_settings, overrides_of(package))
        });
        check_apps(&profile, &applications, apps)?;
    }

    let mut members = BTreeMap::new();
    for (package, locked) in kept.into_iter().chain(resolved) {
        match &locked.release {
            None if locked.is_local => {
                let is_new = !current
                    .packages
                    .get(&package)
                    .is_some_and(|member| member.key == locked.key);
                local_evaluated(evaluated.as_ref(), &package)?.install(
                    &package,
                    &mut store,
                    is_root,
                    &cache,
                    &mut signed,
                    flags.is_offline,
                    is_new,
                )?;
            }
            Some(release) => {
                let key = github::install(
                    &mut store,
                    is_root,
                    &package,
                    &locked.version,
                    release,
                    platform,
                    flags.is_offline,
                )?;
                if key != locked.key {
                    return Err(format!(
                        "{package} unpacked to {key}, but {} says {}",
                        path.display(),
                        locked.key
                    ));
                }
            }
            None => cache::install_into(
                &cache,
                &mut store,
                is_root,
                &package,
                &locked.key,
                Some(&mut signed),
            )?,
        }
        installed(&store, &package, &locked)?;

        let is_pinned = requests.get(&package).and_then(Wanted::version).is_some();
        let member = Member {
            version: locked.version.clone(),
            is_pinned,
            key: locked.key.clone(),
            manifest: locked.manifest.clone(),
            release: locked.release.clone(),
            is_local: locked.is_local,
            bins: locked.bins.clone(),
            apps: locked.apps.clone(),
            app_settings: locked.app_settings.clone(),
            overrides: overrides_of(&package),
            pin: locked.pin.clone().filter(|_| is_pinned),
            extra: BTreeMap::new(),
        };

        members.insert(package.clone(), member);
        lock.insert(&package, &name, locked);
    }

    if !flags.is_locked && (path.exists() || !lock.packages.is_empty()) {
        lock.write(&path).map_err(profile_error)?;
    }

    let configured = Configured {
        should_install_apps: true,
    };

    if same(&current.packages, &members) {
        return Ok(configured);
    }

    let generation = Generation {
        packages: members,
        extra: current.extra,
        ..Generation::default()
    };
    switch(&profile, DEFAULT, &store, generation)?;
    Ok(configured)
}

fn local_evaluated<'a>(
    evaluated: Option<&'a local::Evaluated>,
    package: &str,
) -> Result<&'a local::Evaluated, String> {
    evaluated.ok_or_else(|| format!("{package} comes from rb.package_catalog, which isn't set"))
}

fn alias(index: &LazyIndex, package: &str) -> Option<String> {
    let canonical = index.get().ok()?.canonical(package)?;
    (canonical != package).then(|| {
        format!("{package} is an alias of {canonical}. Write {canonical} in the configuration")
    })
}

fn existing_release<'a>(lock: &'a Lock, package: &str, platform: &str) -> Option<&'a Release> {
    lock.get(package, platform)?.release.as_ref()
}

/// Stops before the configuration runs when a newer rb wrote its lock, and
/// hands the command to that rb.
pub(crate) fn check_lock(script_dir: &Path) -> Result<(), String> {
    match Lock::read(&script_dir.join("rootbeer.lock")) {
        Err(error @ Error::Newer { .. }) => Err(profile_error(error)),
        _ => Ok(()),
    }
}

/// Installs the configuration's apps. `changed` says whether copies that
/// changed since rb installed them are replaced.
pub(crate) fn install_default_apps(changed: Changed) -> Result<(), String> {
    let profile = Profile::open(&directory(false)?, DEFAULT).map_err(profile_error)?;
    install_apps(&profile, Removal::Delete, changed)
}

/// The names the configuration's packages install under.
pub(crate) fn declared(
    packages: Vec<(PackageRequest, Overrides)>,
) -> Result<BTreeSet<String>, String> {
    let (requests, _) = requests(packages)?;
    Ok(requests.into_keys().collect())
}

/// What the configuration asks for by name, and the app settings it asks
/// for each.
fn requests(
    packages: Vec<(PackageRequest, Overrides)>,
) -> Result<(Requests, BTreeMap<String, Overrides>), String> {
    let mut requests = Requests::new();
    let mut overrides = BTreeMap::new();
    for (package, settings) in packages {
        let (name, wanted) = match package {
            PackageRequest::Index { name, version } => (name, Wanted::Index(version)),
            PackageRequest::Release {
                repository,
                tag,
                asset,
                bins,
            } => {
                let mut release = github::Request::new(&repository, tag)?;
                release.asset = asset;
                release.paths = paths(&bins)?;
                (install::named(&repository)?, Wanted::Release(release))
            }
        };

        // A declaration without settings agrees with one that has them.
        let previous = match settings.is_empty() {
            true => None,
            false => overrides.insert(name.clone(), settings),
        };

        if previous.is_some_and(|previous| previous != settings) {
            return Err(format!(
                "the configuration lists {name} with two sets of app settings"
            ));
        }

        let Some(asked) = requests.insert(name.clone(), wanted.clone()) else {
            continue;
        };

        if asked != wanted {
            let reason = match (&asked, &wanted) {
                (Wanted::Index(_), Wanted::Index(_)) => "at two versions",
                _ => "from two sources",
            };
            return Err(format!("the configuration lists {name} {reason}"));
        }
    }

    Ok((requests, overrides))
}

fn paths(bins: &BTreeMap<String, PathBuf>) -> Result<BTreeMap<String, String>, String> {
    bins.iter()
        .map(|(bin, path)| match path.to_str() {
            Some(path) => Ok((bin.clone(), path.to_string())),
            None => Err(format!("{bin}'s path {} isn't UTF-8", path.display())),
        })
        .collect()
}

fn read(path: &Path, is_locked: bool) -> Result<Option<Lock>, String> {
    match Lock::read(path) {
        Ok(lock) => Ok(lock),
        Err(Error::Older { .. }) if is_locked => Err(format!(
            "{} is from an older rb. Run without --locked to replace it",
            path.display()
        )),
        Err(Error::Older { .. }) => {
            eprintln!("replacing {} from an older rb", path.display());
            Ok(None)
        }
        Err(error) => Err(profile_error(error)),
    }
}

enum Stale {
    Missing(String),
    Moved(String, String),
}

/// Picks the entries `rootbeer.lock` keeps. A pin keeps its entry only at its
/// exact version, and an update moves pins too, onto a rebuilt key.
fn reconcile(
    lock: &Lock,
    platform: &str,
    requests: &Requests,
    flags: &PackageLockOptions,
) -> Result<BTreeMap<String, Locked>, Stale> {
    let mut kept = BTreeMap::new();
    for (package, wanted) in requests {
        let locked = lock.get(package, platform);
        let is_kept = locked.is_some_and(|locked| {
            !flags.update.includes(package) && wanted.is_answered_by(locked.into())
        });

        if let Some(locked) = locked.filter(|_| is_kept) {
            kept.insert(package.clone(), locked.clone());
            continue;
        }

        if !flags.is_locked {
            continue;
        }

        return Err(match locked {
            Some(locked) => Stale::Moved(package.clone(), locked.version.clone()),
            None => Stale::Missing(package.clone()),
        });
    }

    Ok(kept)
}

/// A rebuild retires the old key, which stays installable though only its
/// manifest is still signed. App settings never reach a key, so a recipe
/// changes them without a rebuild, and the entry takes the index's.
fn verify(package: &Package, locked: &mut Locked, platform: Platform) -> Result<(), String> {
    let outputs = package.versions.get(&locked.version);
    let manifest = locked.manifest.as_ref();
    let is_signed = match outputs.and_then(|outputs| outputs.get(&platform)) {
        Some(output) if output.key == locked.key => {
            let is_signed = Some(&output.manifest) == manifest
                && output.bins == locked.bins
                && output.apps == locked.apps;
            if is_signed {
                locked.app_settings.clone_from(&output.app_settings);
            }

            is_signed
        }
        _ => manifest.is_some() && package.retired.get(&locked.key) == manifest,
    };

    if !is_signed {
        return Err(format!(
            "{}@{} {} in rootbeer.lock doesn't match the signed index",
            package.name, locked.version, locked.key
        ));
    }

    Ok(())
}

/// Entries are named after what built them, which a lock can't change.
fn installed(store: &Store, package: &str, locked: &Locked) -> Result<(), String> {
    let path = store
        .path(&locked.key)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{} isn't in the store", locked.key))?;

    let expected = output_path(&locked.key, package, &locked.version, "out");
    if path.file_name() != expected.file_name() {
        return Err(format!(
            "rootbeer.lock says {} is {package}@{}, but the store has {}",
            locked.key,
            locked.version,
            path.display()
        ));
    }

    Ok(())
}

fn same(current: &BTreeMap<String, Member>, members: &BTreeMap<String, Member>) -> bool {
    current.len() == members.len()
        && current
            .iter()
            .zip(members)
            .all(|((name, a), (other, b))| name == other && is_same(a, b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rootbeer_core::Update;
    use rootbeer_drv::{AppSettings, Updates};
    use rootbeer_trust::Output;

    fn locked(version: &str) -> Locked {
        Locked {
            version: version.into(),
            key: "a".repeat(32).parse().unwrap(),
            manifest: Some(format!("sha256:{}", "0".repeat(64))),
            release: None,
            is_local: false,
            bins: Default::default(),
            apps: Default::default(),
            app_settings: Default::default(),
            pin: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn requests_are_keyed_by_the_name_they_install_under() {
        let packages = |requests: &[&str]| {
            requests
                .iter()
                .map(|request| {
                    (
                        PackageRequest::parse(request).unwrap(),
                        Overrides::default(),
                    )
                })
                .collect::<Vec<_>>()
        };

        let (accepted, _) = super::requests(packages(&[
            "jq",
            "fd@10.2.0",
            "jq",
            "github:owner/Tool_X@1.0",
        ]))
        .unwrap();
        assert_eq!(accepted.len(), 3);
        assert_eq!(accepted["jq"], Wanted::Index(None));
        assert_eq!(accepted["fd"], Wanted::Index(Some("10.2.0".into())));
        let release = github::Request::new("owner/Tool_X", Some("1.0".into())).unwrap();
        assert_eq!(accepted["tool-x"], Wanted::Release(release));

        let error = super::requests(packages(&["jq", "jq@1.7"])).unwrap_err();
        assert_eq!(error, "the configuration lists jq at two versions");

        let error = super::requests(packages(&["jq", "github:jqlang/jq"])).unwrap_err();
        assert_eq!(error, "the configuration lists jq from two sources");

        // Settings declared once apply wherever the package is listed.
        let orbstack = || PackageRequest::parse("orbstack").unwrap();
        let updates = |updates| Overrides {
            updates: Some(updates),
            location: None,
        };
        let declared = vec![
            (orbstack(), Overrides::default()),
            (orbstack(), updates(Updates::Itself)),
        ];
        let (_, overrides) = super::requests(declared).unwrap();
        assert_eq!(overrides["orbstack"], updates(Updates::Itself));

        let declared = vec![
            (orbstack(), updates(Updates::Itself)),
            (orbstack(), updates(Updates::Rootbeer)),
        ];
        assert_eq!(
            super::requests(declared).unwrap_err(),
            "the configuration lists orbstack with two sets of app settings"
        );
    }

    #[test]
    fn a_pin_keeps_its_version_until_update() {
        let mut lock = Lock::default();
        lock.insert("jq", "aarch64-macos", locked("1.8.2"));
        let plain = PackageLockOptions::default();
        let update = PackageLockOptions {
            update: Update::Everything,
            ..PackageLockOptions::default()
        };
        let only_fd = PackageLockOptions {
            update: Update::Only(["fd".to_string()].into()),
            ..PackageLockOptions::default()
        };
        let only_jq = PackageLockOptions {
            update: Update::Only(["jq".to_string()].into()),
            ..PackageLockOptions::default()
        };
        let strict = PackageLockOptions {
            is_locked: true,
            ..PackageLockOptions::default()
        };

        let kept = |version: Option<&str>, flags| {
            let requests = Requests::from([("jq".into(), Wanted::Index(version.map(Into::into)))]);
            reconcile(&lock, "aarch64-macos", &requests, flags).map(|kept| kept.contains_key("jq"))
        };
        assert!(matches!(kept(None, &plain), Ok(true)));
        assert!(matches!(kept(Some("1.8.2"), &plain), Ok(true)));
        assert!(matches!(kept(Some("1.7"), &plain), Ok(false)));
        assert!(matches!(kept(None, &update), Ok(false)));
        assert!(matches!(kept(Some("1.8.2"), &update), Ok(false)));
        assert!(matches!(kept(None, &only_fd), Ok(true)));
        assert!(matches!(kept(None, &only_jq), Ok(false)));
        assert!(matches!(kept(Some("1.8.2"), &strict), Ok(true)));

        // A line the lock wasn't resolved from doesn't keep a version in it.
        assert!(matches!(kept(Some("1.8"), &plain), Ok(false)));
        let mut lined = Lock::default();
        let entry = Locked {
            pin: Some("1.8".into()),
            ..locked("1.8.2")
        };
        lined.insert("jq", "aarch64-macos", entry);
        let on_line = |version: &str, flags| {
            let requests = Requests::from([("jq".into(), Wanted::Index(Some(version.into())))]);
            reconcile(&lined, "aarch64-macos", &requests, flags).map(|kept| kept.contains_key("jq"))
        };
        assert!(matches!(on_line("1.8", &strict), Ok(true)));
        assert!(matches!(on_line("1.8", &update), Ok(false)));
        assert!(matches!(on_line("1.8.2", &plain), Ok(false)));

        let moved = kept(Some("1.7"), &strict);
        assert!(matches!(moved, Err(Stale::Moved(_, version)) if version == "1.8.2"));

        let requests = Requests::from([("fd".into(), Wanted::Index(None))]);
        let missing = reconcile(&lock, "aarch64-macos", &requests, &strict);
        assert!(matches!(missing, Err(Stale::Missing(package)) if package == "fd"));
    }

    #[test]
    fn a_kept_entry_must_match_what_the_index_signed() {
        let mut package = Package {
            name: "jq".into(),
            description: String::new(),
            license: "MIT".into(),
            default: BTreeMap::new(),
            versions: BTreeMap::new(),
            ..Package::default()
        };
        let platform = Platform::Aarch64Macos;
        let mut entry = locked("1.8.2");
        assert!(verify(&package, &mut entry, platform).is_err());

        package
            .retired
            .insert(entry.key.clone(), entry.manifest.clone().unwrap());
        assert!(verify(&package, &mut entry, platform).is_ok());

        let output = Output {
            key: entry.key.clone(),
            manifest: entry.manifest.clone().unwrap(),
            bins: ["jq".to_string()].into(),
            apps: Default::default(),
            app_settings: Default::default(),
            details: Default::default(),
        };
        let outputs = BTreeMap::from([(platform, output)]);
        package.versions.insert("1.8.2".into(), outputs);
        assert!(verify(&package, &mut entry, platform).is_err());

        let mut entry = Locked {
            bins: ["jq".to_string()].into(),
            ..entry
        };
        assert!(verify(&package, &mut entry, platform).is_ok());
    }

    #[test]
    fn a_kept_entry_takes_the_app_settings_the_index_signed() {
        let platform = Platform::Aarch64Macos;
        let apps = BTreeMap::from([("Jq.app".to_string(), "Jq.app".to_string())]);
        let mut entry = Locked {
            apps: apps.clone(),
            ..locked("1.8.2")
        };
        let settings = BTreeMap::from([(
            "Jq.app".to_string(),
            AppSettings {
                updates: Updates::Itself,
                ..AppSettings::default()
            },
        )]);
        let output = Output {
            key: entry.key.clone(),
            manifest: entry.manifest.clone().unwrap(),
            bins: Default::default(),
            apps,
            app_settings: settings.clone(),
            details: Default::default(),
        };
        let package = Package {
            name: "jq".into(),
            versions: BTreeMap::from([("1.8.2".into(), BTreeMap::from([(platform, output)]))]),
            ..Package::default()
        };

        assert!(verify(&package, &mut entry, platform).is_ok());
        assert_eq!(entry.app_settings, settings);
    }

    #[test]
    fn a_dropped_package_loses_only_this_platforms_entry() {
        let mut lock = Lock::default();
        lock.insert("slack", "aarch64-macos", locked("4.0"));
        lock.insert("jq", "aarch64-macos", locked("1.8.2"));
        lock.insert("jq", "x86_64-linux", locked("1.8.2"));

        lock.retain("x86_64-linux", |name| name != "jq");
        assert!(lock.get("slack", "aarch64-macos").is_some());
        assert!(lock.get("jq", "aarch64-macos").is_some());
        assert!(lock.get("jq", "x86_64-linux").is_none());

        lock.retain("aarch64-macos", |name| name == "jq");
        assert!(!lock.packages.contains_key("slack"));
    }
}
