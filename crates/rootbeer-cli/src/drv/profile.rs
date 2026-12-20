use super::cache::{self, Signed};
use super::github;
use super::install::{self, LazyIndex, Source, Wanted};
use super::local::{self, Evaluated};
use super::{migrate, this_platform, HELPER};
use rootbeer_core::env::{profiles, DEFAULT, USER};
use rootbeer_profile::{
    AppSettings, Applications, Changed, Generation, InstalledApp, Location, Member, Overrides,
    Profile, Removal, Updates,
};
use rootbeer_store::{Store, ROOT};
use rustix::process::getuid;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(clap::Args, Debug)]
pub(crate) struct UseArgs {
    /// Each `name[@version]`, or `github:owner/repo[@tag]` for a release's
    /// asset. A version pins the package, and otherwise it follows the
    /// platform's default or the latest release
    #[arg(required_unless_present = "should_update")]
    packages: Vec<String>,
    /// Updates these packages, or every package. `rb update` replaces it
    #[arg(long = "update", hide = true)]
    should_update: bool,
    /// A checkout of recipes, with `packages/` and `host.lua`, whose
    /// packages stand in for the index's. Only the packages named are built
    /// from it
    #[arg(long)]
    catalog: Option<PathBuf>,
    #[command(flatten)]
    source: Source,
    /// Who updates these packages' apps instead of what the packages say
    #[arg(long, requires = "packages", value_parser = setting::<Updates>(["rootbeer", "self"]))]
    updates: Option<Updates>,
    /// Where these packages' apps go, `system` being /Applications
    #[arg(long, requires = "packages", value_parser = setting::<Location>(["user", "system"]))]
    location: Option<Location>,
}

/// An app setting by the names its type serializes.
fn setting<T>(names: [&'static str; 2]) -> impl clap::builder::TypedValueParser<Value = T>
where
    T: serde::de::DeserializeOwned + Clone + Send + Sync + 'static,
{
    use clap::builder::TypedValueParser;

    clap::builder::PossibleValuesParser::new(names)
        .try_map(|value| serde_json::from_value(serde_json::Value::String(value)))
}

pub(crate) fn add(args: &UseArgs) -> Result<(), String> {
    let mut requests = BTreeMap::new();
    for request in &args.packages {
        let (name, wanted) = Wanted::parse(request)?;
        let asked = requests.insert(name.clone(), wanted.clone());
        if asked.is_some_and(|asked| asked != wanted) {
            return Err(format!("conflicting requests for {name}"));
        }
    }

    let directory = directory(true)?;
    let profile = Profile::open(&directory, USER).map_err(profile_error)?;
    let mut generation = current(&profile)?;
    let index = LazyIndex::new(&args.source);
    let is_known = |name: &str| generation.packages.contains_key(name);
    let mut requests = install::resolve_aliases(requests, is_known, &index)?;

    let named = requests.keys().cloned().collect::<Vec<_>>();
    // Pinned first, so a checkout evaluates the version the pin keeps.
    pin(&generation.packages, &mut requests, args.should_update);
    let evaluated = match &args.catalog {
        Some(root) => local::shadow(&mut requests, root, this_platform()?)?,
        None => None,
    };

    let requests = planned(&generation.packages, requests, args.should_update);

    // A package that stays as it is takes new settings without installing
    // again. One that's installing takes them once it resolves.
    let overrides = Overrides {
        updates: args.updates,
        location: args.location,
    };

    let mut is_resettled = false;
    for name in named.iter().filter(|name| !requests.contains_key(*name)) {
        let Some(member) = generation.packages.get_mut(name) else {
            continue;
        };

        overrides
            .check(name, &member.apps, &member.app_settings)
            .map_err(profile_error)?;
        let merged = member.overrides.merge(overrides);
        is_resettled |= merged != member.overrides;
        member.overrides = merged;
    }

    if requests.is_empty() && !is_resettled {
        eprintln!("nothing to install, your {USER} profile already has these packages");
        return install_apps(&profile, Removal::Delete, Changed::Leave);
    }

    install_requests(
        &profile,
        generation,
        requests,
        &index,
        evaluated.as_ref(),
        overrides,
        |_, error| Err(error),
    )
}

/// Installs `requests` into `profile`, with `overrides` over each one's app
/// settings.
pub(super) fn install_requests(
    profile: &Profile,
    mut generation: Generation,
    requests: BTreeMap<String, Wanted>,
    index: &LazyIndex,
    evaluated: Option<&Evaluated>,
    overrides: Overrides,
    mut unmatched: impl FnMut(&str, String) -> Result<(), String>,
) -> Result<(), String> {
    let (mut store, is_root) = install::open_store()?;
    let _held = store.hold().map_err(|error| error.to_string())?;
    let mut signed = Signed::new(|name| {
        index
            .get()?
            .package(name)
            .map_err(|error| error.to_string())
    });
    let cache = index.source().cache();
    let platform = this_platform()?;

    let mut members = Vec::new();
    for (name, wanted) in requests {
        let member = match &wanted {
            Wanted::Index(version) => signed
                .package(&name)
                .and_then(|package| install::select(package, version.as_deref(), platform))
                .map(|(resolved, output)| Member {
                    pin: install::line(version.as_deref(), &resolved),
                    version: resolved,
                    is_pinned: version.is_some(),
                    key: output.key.clone(),
                    manifest: Some(output.manifest.clone()),
                    release: None,
                    is_local: false,
                    bins: output.bins.clone(),
                    apps: output.apps.clone(),
                    app_settings: output.app_settings.clone(),
                    overrides: Overrides::default(),
                    extra: BTreeMap::new(),
                }),
            Wanted::Release(request) => {
                let previous = generation
                    .packages
                    .get(&name)
                    .and_then(|member| member.release.as_ref());
                github::resolve(&mut store, is_root, &name, request, platform, previous).map(
                    |resolved| Member {
                        version: resolved.version,
                        is_pinned: request.tag.is_some(),
                        key: resolved.key,
                        manifest: None,
                        bins: resolved.release.paths.keys().cloned().collect(),
                        release: Some(resolved.release),
                        is_local: false,
                        apps: BTreeMap::new(),
                        app_settings: BTreeMap::new(),
                        overrides: Overrides::default(),
                        pin: None,
                        extra: BTreeMap::new(),
                    },
                )
            }
            Wanted::Local { version, .. } => evaluated
                .ok_or_else(|| format!("{name} needs --catalog"))
                .and_then(|evaluated| evaluated.package(&name))
                .map(|(target, package)| Member {
                    version: target.version.clone(),
                    is_pinned: version.is_some(),
                    key: package.build.clone(),
                    manifest: None,
                    release: None,
                    is_local: true,
                    bins: package.metadata.bins.clone(),
                    apps: package.metadata.apps.clone(),
                    app_settings: package.metadata.app_settings.clone(),
                    overrides: Overrides::default(),
                    pin: install::line(version.as_deref(), &target.version),
                    extra: BTreeMap::new(),
                }),
        };

        let mut member = match member {
            Ok(member) => member,
            Err(error) => {
                unmatched(&name, error)?;
                continue;
            }
        };

        overrides
            .check(&name, &member.apps, &member.app_settings)
            .map_err(profile_error)?;
        let existing = generation.packages.get(&name);
        let kept = existing.map(|member| member.overrides).unwrap_or_default();
        member.overrides = kept.merge(overrides);

        let existing = generation.packages.get(&name);
        if !existing.is_some_and(|existing| is_same(existing, &member)) {
            members.push((name, member));
        }
    }

    let before = current(profile)?;
    if members.is_empty() && generation == before {
        eprintln!("your {USER} profile is already up to date");
        return install_apps(profile, Removal::Delete, Changed::Leave);
    }

    // Including members whose only change is their settings.
    if let Some(applications) = applications() {
        let resettled = generation
            .packages
            .iter()
            .filter(|(name, member)| before.packages.get(*name) != Some(*member));
        let apps = members
            .iter()
            .map(|(name, member)| (name, member))
            .chain(resettled)
            .flat_map(|(_, member)| located(&member.apps, &member.app_settings, member.overrides));
        check_apps(profile, &applications, apps)?;
    }

    // A release is in the store once it resolves.
    for (name, member) in members {
        match (&member.release, member.is_local) {
            (Some(_), _) => {}
            (None, true) => evaluated
                .ok_or_else(|| format!("{name} needs --catalog"))?
                .install(&name, &mut store, is_root, &cache, &mut signed, false, true)?,
            (None, false) => cache::install_into(
                &cache,
                &mut store,
                is_root,
                &name,
                &member.key,
                Some(&mut signed),
            )?,
        }
        generation.packages.insert(name, member);
    }

    switch(profile, USER, &store, generation)?;
    install_apps(profile, Removal::Delete, Changed::Leave)
}

/// Drops what the generation already has, unless updating. An update keeps a
/// pin when the request names no version, and with nothing named it updates
/// everything but what a local catalog built.
pub(super) fn planned(
    packages: &BTreeMap<String, Member>,
    mut requests: BTreeMap<String, Wanted>,
    should_update: bool,
) -> BTreeMap<String, Wanted> {
    if should_update && requests.is_empty() {
        requests = packages
            .iter()
            .filter(|(_, member)| !member.is_local)
            .map(|(name, member)| (name.clone(), unpinned(member)))
            .collect();
    }

    pin(packages, &mut requests, should_update);
    requests.retain(|name, wanted| {
        let member = packages.get(name);
        should_update
            || !member.is_some_and(|member| {
                member.is_pinned == wanted.version().is_some()
                    && wanted.is_answered_by(member.into())
            })
    });

    requests
}

/// An update keeps a member's pin when the request names no version. A pin
/// to a release line stays on the line.
fn pin(
    packages: &BTreeMap<String, Member>,
    requests: &mut BTreeMap<String, Wanted>,
    should_update: bool,
) {
    for (name, wanted) in requests {
        let pinned = packages.get(name).filter(|member| member.is_pinned);
        if let (true, None, Some(member)) = (should_update, wanted.version(), pinned) {
            wanted.pin(member.pin.clone().unwrap_or_else(|| member.version.clone()));
        }
    }
}

/// What a member was asked for, without its version.
fn unpinned(member: &Member) -> Wanted {
    match &member.release {
        Some(release) => Wanted::Release(github::Request::again(release)),
        None => Wanted::Index(None),
    }
}

/// Ignores fields a newer rb added, which never change what's linked.
pub(super) fn is_same(a: &Member, b: &Member) -> bool {
    let strip = |member: &Member| Member {
        pin: None,
        extra: BTreeMap::new(),
        ..member.clone()
    };

    strip(a) == strip(b)
}

/// Removes packages from `user`. Keeping their apps hands the copies to the
/// user.
pub(crate) fn remove(names: &[String], removal: Removal) -> Result<(), String> {
    let directory = directory(false)?;
    let profile = Profile::open(&directory, USER).map_err(profile_error)?;
    let mut generation = current(&profile)?;
    let names = names.iter().collect::<BTreeSet<_>>();
    let source = Source::default();
    let index = LazyIndex::new(&source);
    for name in names {
        if generation.packages.remove(name).is_some() {
            continue;
        }

        // An alias names what the profile records under the package's name.
        let canonical = index.get().ok().and_then(|index| index.canonical(name));
        let is_removed = canonical
            .filter(|canonical| canonical != name)
            .is_some_and(|canonical| generation.packages.remove(&canonical).is_some());

        if !is_removed {
            return Err(format!("{name} isn't in your {USER} profile"));
        }
    }

    let (store, _) = install::open_store()?;
    switch(&profile, USER, &store, generation)?;
    install_apps(&profile, removal, Changed::Leave)
}

pub(crate) fn rollback() -> Result<(), String> {
    let directory = directory(false)?;
    let profile = Profile::open(&directory, USER).map_err(profile_error)?;
    let number = profile.rollback().map_err(profile_error)?;
    eprintln!("{USER} profile is now generation {number}");
    install_apps(&profile, Removal::Delete, Changed::Leave)
}

pub(crate) fn generations() -> Result<(), String> {
    let directory = directory(false)?;
    let profile = Profile::open_shared(&directory, USER).map_err(profile_error)?;
    let current = profile.current_number().map_err(profile_error)?;
    let apps = profile.installed_apps().map_err(profile_error)?;
    for number in profile.generations().map_err(profile_error)? {
        let is_current = Some(number) == current;
        let marker = if is_current { '*' } else { ' ' };
        let contents = match profile.read(number) {
            Ok(generation) => generation
                .packages
                .iter()
                .map(|(name, member)| match is_current {
                    true => format!("{name}@{}{}", member.version, copies(&apps, name, member)),
                    false => format!("{name}@{}", member.version),
                })
                .collect::<Vec<_>>()
                .join(" "),
            Err(error) => format!("unreadable, {}", profile_error(error)),
        };

        println!("{marker} {number:>4}  {contents}");
    }

    Ok(())
}

/// The copies of `package`'s apps that aren't its bundle, as an app that
/// updates itself leaves them.
fn copies(apps: &[InstalledApp], package: &str, member: &Member) -> String {
    let differing = apps
        .iter()
        .filter(|app| app.package == package && (app.has_changed || app.key != member.key))
        .map(|app| {
            let name = app.path.file_name().unwrap_or_default().to_string_lossy();
            match &app.version {
                Some(version) => format!("{name} is {version}"),
                None => format!("{name} differs"),
            }
        })
        .collect::<Vec<_>>();

    match differing.is_empty() {
        true => String::new(),
        false => format!(" ({})", differing.join(", ")),
    }
}

/// What the profile `name` has, nothing before its first generation.
pub(crate) fn packages(name: &str) -> Result<BTreeSet<String>, String> {
    if fs::symlink_metadata(profiles()).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    {
        return Ok(BTreeSet::new());
    }

    let profile = Profile::open_shared(&directory(false)?, name).map_err(profile_error)?;
    let current = profile.current().map_err(profile_error)?;
    Ok(current
        .map(|generation| generation.packages.into_keys().collect())
        .unwrap_or_default())
}

/// Moves `names` in `user`, or with none named everything but what a local
/// catalog built.
pub(crate) fn update(names: &BTreeSet<String>) -> Result<(), String> {
    let directory = directory(true)?;
    let profile = Profile::open(&directory, USER).map_err(profile_error)?;
    let generation = current(&profile)?;
    let requests = generation
        .packages
        .iter()
        .filter(|(name, _)| names.contains(*name))
        .map(|(name, member)| (name.clone(), unpinned(member)))
        .collect::<BTreeMap<_, _>>();

    // An empty request would update everything.
    if !names.is_empty() && requests.is_empty() {
        return Ok(());
    }

    let requests = planned(&generation.packages, requests, true);
    install_requests(
        &profile,
        generation,
        requests,
        &LazyIndex::new(&Source::default()),
        None,
        Overrides::default(),
        |_, error| Err(error),
    )
}

pub(crate) fn install_rootbeer() -> Result<(), String> {
    let directory = directory(true)?;
    let user = Profile::open(&directory, USER).map_err(profile_error)?;
    let generation = current(&user)?;
    let requests = BTreeMap::from([("rootbeer".to_string(), Wanted::Index(None))]);
    install_requests(
        &user,
        generation,
        requests,
        &LazyIndex::new(&Source::default()),
        None,
        Overrides::default(),
        |_, error| Err(error),
    )
}

/// While the old profiles stay on PATH, an rb from before /opt/rb can still be
/// the one a shell finds. Installing rootbeer into `user` shadows it, and puts
/// `rb migrate` within reach even when a fetched rb ran this command.
pub(crate) fn keep_rootbeer() -> Result<(), String> {
    if !rootbeer_core::env::is_legacy_live() {
        return Ok(());
    }

    let directory = directory(true)?;
    if has_rootbeer(&directory, DEFAULT)? || has_rootbeer(&directory, USER)? {
        return Ok(());
    }

    install_rootbeer()
}

fn has_rootbeer(directory: &Path, name: &str) -> Result<bool, String> {
    let profile = Profile::open_shared(directory, name).map_err(profile_error)?;
    let current = profile.current().map_err(profile_error)?;
    Ok(current.is_some_and(|generation| generation.packages.contains_key("rootbeer")))
}

pub(super) fn switch(
    profile: &Profile,
    name: &str,
    store: &Store,
    generation: Generation,
) -> Result<(), String> {
    let locate = |key: &_| {
        store
            .path(key)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("{key} isn't in the store"))
    };

    let number = profile.create(generation, locate).map_err(profile_error)?;
    eprintln!("{name} profile is now generation {number}");
    Ok(())
}

pub(super) fn check_apps<'a>(
    profile: &Profile,
    applications: &Applications,
    apps: impl IntoIterator<Item = (&'a String, Location)>,
) -> Result<(), String> {
    let legacy = migrate::legacy_apps(&applications.user)?;
    let apps = apps
        .into_iter()
        .filter(|(app, _)| !legacy.contains(*app))
        .map(|(app, location)| (app.as_str(), location));
    profile
        .check_apps(applications, apps)
        .map_err(profile_error)
}

/// Each app with the location its export asks for, unless overridden.
pub(super) fn located<'a>(
    apps: &'a BTreeMap<String, String>,
    settings: &'a BTreeMap<String, AppSettings>,
    overrides: Overrides,
) -> impl Iterator<Item = (&'a String, Location)> {
    apps.keys().map(move |app| {
        let export = settings.get(app).copied().unwrap_or_default();
        (app, overrides.apply(export).location)
    })
}

pub(super) fn install_apps(
    profile: &Profile,
    removal: Removal,
    changed: Changed,
) -> Result<(), String> {
    let Some(applications) = applications() else {
        return Ok(());
    };

    let generation = current(profile)?;
    let apps = generation
        .packages
        .values()
        .flat_map(|member| member.apps.keys());
    migrate::release_legacy_apps(&applications.user, apps)?;

    let deployed = profile
        .install_apps(&applications, removal, changed)
        .map_err(profile_error)?;
    for problem in deployed.problems {
        eprintln!("warning: {problem}");
    }

    if !deployed.migrated.is_empty() {
        eprintln!(
            "note: {} {} now a copy rather than a link. Pin it to the Dock or add it as a \
             login item again if either stopped opening it",
            deployed.migrated.join(", "),
            if deployed.migrated.len() == 1 {
                "is"
            } else {
                "are"
            },
        );
    }

    for app in deployed.changed {
        eprintln!(
            "warning: {app} changed since rb installed it, so rb left it as it is. Delete it \
             to have rb install its own"
        );
    }

    for app in deployed.running {
        eprintln!("note: {app} is running, and picks up the new version when it restarts");
    }

    Ok(())
}

/// None under sudo with HOME kept, so root never writes into a user's home
/// or into `/Applications`.
pub(super) fn applications() -> Option<Applications> {
    if !cfg!(target_os = "macos") {
        return None;
    }

    let home = PathBuf::from(std::env::var_os("HOME")?);
    let is_own = home.is_absolute()
        && fs::metadata(&home).is_ok_and(|metadata| metadata.uid() == getuid().as_raw());
    is_own.then(|| Applications {
        user: home.join("Applications"),
        system: PathBuf::from("/Applications"),
    })
}

pub(super) fn current(profile: &Profile) -> Result<Generation, String> {
    let current = profile.current().map_err(profile_error)?;
    Ok(current.unwrap_or_default())
}

pub(super) fn directory(should_create: bool) -> Result<PathBuf, String> {
    let directory = profiles();
    let uid = getuid();
    let at = |error: io::Error| format!("{}: {error}", directory.display());

    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && metadata.uid() == uid.as_raw() => {}
        Ok(_) => return Err(format!("{} isn't a directory you own", directory.display())),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(at(error)),
        Err(_) if !should_create => return Err(format!("{USER} has no generations")),
        Err(_) if uid.is_root() => {
            let parent = Path::new(ROOT).join("profiles");
            fs::create_dir_all(&parent)
                .map_err(|error| format!("{}: {error}", parent.display()))?;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .map_err(at)?;
        }
        Err(_) => {
            super::setup::ensure()?;
            let status = Command::new(HELPER)
                .arg("profile")
                .stdout(Stdio::null())
                .status()
                .map_err(|error| format!("{HELPER}: {error}"))?;
            if !status.success() {
                return Err(format!("{HELPER} profile {status}"));
            }
        }
    }

    Ok(directory)
}

pub(super) fn profile_error(error: rootbeer_profile::Error) -> String {
    let reason = error.to_string();
    if let rootbeer_profile::Error::Newer { .. } = error {
        crate::newer::relaunch(&reason);
    }

    reason
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(version: &str, is_pinned: bool) -> Member {
        Member {
            version: version.into(),
            is_pinned,
            key: "a".repeat(32).parse().unwrap(),
            manifest: Some(format!("sha256:{}", "0".repeat(64))),
            release: None,
            is_local: false,
            bins: Default::default(),
            apps: Default::default(),
            app_settings: Default::default(),
            overrides: Overrides::default(),
            pin: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn an_update_keeps_pins_and_a_plain_use_skips_what_is_there() {
        let packages = BTreeMap::from([
            ("jj".to_string(), member("0.30", true)),
            ("fd".to_string(), member("10.2.0", false)),
        ]);
        let ask = |requests: &[(&str, Option<&str>)]| {
            requests
                .iter()
                .map(|(name, version)| {
                    let version = version.map(str::to_string);
                    (name.to_string(), Wanted::Index(version))
                })
                .collect::<BTreeMap<_, _>>()
        };

        let everything = planned(&packages, BTreeMap::new(), true);
        assert_eq!(everything, ask(&[("fd", None), ("jj", Some("0.30"))]));

        let named = planned(&packages, ask(&[("jj", None)]), true);
        assert_eq!(named, ask(&[("jj", Some("0.30"))]));

        let plain = planned(&packages, ask(&[("fd", None), ("jj", Some("0.30"))]), false);
        assert!(plain.is_empty());

        let unpinned = planned(&packages, ask(&[("jj", None), ("rg", None)]), false);
        assert_eq!(unpinned, ask(&[("jj", None), ("rg", None)]));
    }

    #[test]
    fn a_pin_to_a_release_line_stays_on_the_line() {
        let line = Member {
            pin: Some("24".into()),
            ..member("24.22.3", true)
        };
        let packages = BTreeMap::from([
            ("node".to_string(), line),
            ("python".to_string(), member("3.15.2", true)),
        ]);
        let ask = |name: &str, version: Option<&str>| {
            let version = version.map(str::to_string);
            BTreeMap::from([(name.to_string(), Wanted::Index(version))])
        };

        // The line is asked for again, so an update finds its newest version.
        let updated = planned(&packages, ask("node", None), true);
        assert_eq!(updated, ask("node", Some("24")));
        assert!(planned(&packages, ask("node", Some("24")), false).is_empty());

        // An exact pin is in the line, and still isn't a pin to it.
        let exact = planned(&packages, ask("python", Some("3.15")), false);
        assert_eq!(exact, ask("python", Some("3.15")));
        let narrowed = planned(&packages, ask("node", Some("24.22.3")), false);
        assert_eq!(narrowed, ask("node", Some("24.22.3")));
    }

    #[test]
    fn an_update_keeps_a_release_pinned_to_its_tag() {
        let release = rootbeer_profile::Release {
            repository: "BurntSushi/ripgrep".into(),
            asset: "rg.tar.gz".into(),
            url: String::new(),
            sha256: "0".repeat(64).try_into().unwrap(),
            format: rootbeer_drv::Format::TarGz,
            paths: BTreeMap::from([("rg".into(), "rg".into())]),
            libc: None,
            should_keep_asset: false,
            should_keep_paths: false,
        };
        let ripgrep = |is_pinned| Member {
            manifest: None,
            release: Some(release.clone()),
            is_local: false,
            bins: ["rg".to_string()].into(),
            ..member("14.1.1", is_pinned)
        };
        let latest = github::Request::new("BurntSushi/ripgrep", None).unwrap();
        let pinned = github::Request {
            tag: Some("14.1.1".into()),
            ..latest.clone()
        };

        let packages = BTreeMap::from([("ripgrep".to_string(), ripgrep(true))]);
        let everything = planned(&packages, BTreeMap::new(), true);
        assert_eq!(everything["ripgrep"], Wanted::Release(pinned));

        let packages = BTreeMap::from([("ripgrep".to_string(), ripgrep(false))]);
        let asked = BTreeMap::from([("ripgrep".to_string(), Wanted::Release(latest.clone()))]);
        assert!(planned(&packages, asked.clone(), false).is_empty());
        assert_eq!(
            planned(&packages, asked, true)["ripgrep"],
            Wanted::Release(latest)
        );

        let index = BTreeMap::from([("ripgrep".to_string(), Wanted::Index(None))]);
        assert_eq!(planned(&packages, index.clone(), false), index);

        let mut kept = ripgrep(false);
        if let Some(release) = &mut kept.release {
            release.should_keep_asset = true;
        }
        let packages = BTreeMap::from([("ripgrep".to_string(), kept)]);
        let Wanted::Release(again) = &planned(&packages, BTreeMap::new(), true)["ripgrep"] else {
            panic!("ripgrep is a release");
        };
        assert_eq!(again.asset.as_deref(), Some("rg.tar.gz"));
    }

    #[test]
    fn a_local_build_answers_only_its_own_key_and_updates_leave_it() {
        let local = Member {
            manifest: None,
            is_local: true,
            ..member("1.0", false)
        };
        let packages = BTreeMap::from([("jq".to_string(), local.clone())]);
        assert!(planned(&packages, BTreeMap::new(), true).is_empty());

        let wanted = |key: &str, bins: &[&str]| Wanted::Local {
            version: None,
            key: key.parse().unwrap(),
            bins: bins.iter().map(|bin| bin.to_string()).collect(),
            apps: BTreeMap::new(),
            app_settings: BTreeMap::new(),
        };
        let same = wanted(local.key.as_str(), &[]);
        let rebuilt = wanted(&"b".repeat(32), &[]);
        let exported = wanted(local.key.as_str(), &["jq"]);
        let ask = |wanted: &Wanted| BTreeMap::from([("jq".to_string(), wanted.clone())]);
        assert!(planned(&packages, ask(&same), false).is_empty());
        assert_eq!(planned(&packages, ask(&rebuilt), false), ask(&rebuilt));
        assert_eq!(planned(&packages, ask(&exported), false), ask(&exported));
        assert_eq!(
            planned(&packages, ask(&Wanted::Index(None)), false),
            ask(&Wanted::Index(None))
        );
    }

    #[test]
    fn fields_from_a_newer_rb_never_make_a_member_differ() {
        let mut newer = member("0.30", true);
        newer.extra.insert("signed".into(), true.into());
        assert!(is_same(&newer, &member("0.30", true)));
        assert!(!is_same(&newer, &member("0.31", true)));
    }
}
