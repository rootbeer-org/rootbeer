mod artifact;
mod bump;
mod cache;
mod catalog;
mod configuration;
pub(crate) mod gc;
mod git;
mod github;
mod index;
mod install;
mod latest;
mod listing;
mod local;
pub(crate) mod migrate;
mod plan;
pub(crate) mod profile;
pub(crate) mod run;
pub(crate) mod search;
pub(crate) mod setup;
mod trees;
mod updates;
mod version;

pub(crate) use configuration::{check_lock, configure, declared, install_default_apps};

use rootbeer_cache::Cache;
use rootbeer_drv::{
    extract_path, fetch_path, linked_closure, output_path, Build, Derivation, Key, Platform,
    STORE_ROOT,
};
use rootbeer_eval::{Catalog, Graph, Host, Patches, Target};
use rootbeer_sandbox::Request;
use rootbeer_store::{Store, ROOT};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(clap::Args, Debug)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Print a package's derivations and their keys
    Show {
        /// `name` or `name@version`; defaults to the platform's default version
        package: String,
        /// Defaults to this machine's platform
        #[arg(long, value_parser = parse_platform)]
        platform: Option<Platform>,
        #[command(flatten)]
        sources: Sources,
    },
    /// Print every declared version on every platform with its keys, as JSON lines
    Keys {
        #[command(flatten)]
        sources: Sources,
    },
    /// Compare two `keys` outputs: added, removed, and changed packages, and why
    Diff { base: PathBuf, head: PathBuf },
    /// Export a package's built output and its runtime references to a directory
    Export {
        /// `name` or `name@version`; defaults to the platform's default version
        package: String,
        directory: PathBuf,
        #[command(flatten)]
        sources: Sources,
    },
    /// Install every output exported to a directory, references first
    Import { directory: PathBuf },
    /// Push every output exported to a directory to a registry
    Publish {
        directory: PathBuf,
        #[command(flatten)]
        registry: cache::Registry,
    },
    /// Write a package index entry for each package with outputs in a namespace
    Index {
        directory: PathBuf,
        #[command(flatten)]
        registry: cache::Registry,
        #[command(flatten)]
        sources: Sources,
    },
    /// Merge index entries into a TUF repository and sign it with the online
    /// key
    Sign {
        repository: PathBuf,
        /// The online key as PKCS#8 DER
        #[arg(long)]
        key: PathBuf,
        /// Entries from `rb drv index`, or none to only renew the signatures
        entries: Option<PathBuf>,
    },
    /// Install a package from the signed index, after what it references
    Install(install::Args),
    /// Add a version to a recipe as its default, pinning each platform's
    /// download, and drop versions beyond --keep
    Bump(bump::Args),
    /// Find newer upstream versions for recipes, as JSON lines for rb drv bump
    Updates(updates::Args),
    /// Print the verified package index as JSON, for tools like the package
    /// browser
    Catalog {
        #[command(flatten)]
        source: install::Source,
    },
    /// Print, as JSON levels, the packages CI must build because no cache has them
    Plan {
        /// Each `name` or `name@version`, or every declared version when none
        /// are named. A name without a default version on the platform is
        /// left out
        packages: Vec<String>,
        #[arg(long, value_parser = parse_platform)]
        platform: Platform,
        #[command(flatten)]
        caches: cache::Caches,
        #[command(flatten)]
        sources: Sources,
    },
    /// Fetch, build, and check a package and its dependencies on this machine
    Build {
        /// `name` or `name@version`; defaults to the platform's default version
        package: String,
        /// Show build output as it happens, as well as logging it
        #[arg(long = "verbose")]
        is_verbose: bool,
        /// Fail instead of building a dependency the store and caches lack
        #[arg(long = "require-dependencies")]
        should_require_dependencies: bool,
        #[command(flatten)]
        caches: cache::Caches,
        #[command(flatten)]
        sources: Sources,
    },
    /// Record the tree digest of each declared prebuilt archive that lacks
    /// one
    Trees(trees::Args),
}

#[derive(clap::Args, Debug)]
struct Sources {
    /// Directory of recipe files
    #[arg(long, default_value = "packages")]
    catalog: PathBuf,
    /// Lua file of host toolchain stand-ins by platform
    #[arg(long, default_value = "host.lua")]
    host: PathBuf,
}

/// One line of `rb drv keys`. The build is kept so `diff` can say what changed.
#[derive(Serialize, Deserialize)]
struct Line {
    name: String,
    version: String,
    platform: Platform,
    key: Key,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check: Option<Key>,
    build: Build,
}

pub fn run(args: Args) {
    let result = match args.command {
        Command::Show {
            package,
            platform,
            sources,
        } => show(&sources, &package, platform),
        Command::Keys { sources } => keys(&sources),
        Command::Diff { base, head } => diff(&base, &head),
        Command::Plan {
            packages,
            platform,
            caches,
            sources,
        } => plan::plan(&sources, &packages, platform, &caches),
        Command::Build {
            package,
            is_verbose,
            should_require_dependencies,
            caches,
            sources,
        } => build(
            &sources,
            &package,
            is_verbose,
            should_require_dependencies,
            &caches,
        ),
        Command::Export {
            package,
            directory,
            sources,
        } => artifact::export(&sources, &package, &directory),
        Command::Import { directory } => artifact::import(&directory),
        Command::Publish {
            directory,
            registry,
        } => artifact::publish(&directory, &registry),
        Command::Index {
            directory,
            registry,
            sources,
        } => index::index(&sources, &directory, &registry),
        Command::Sign {
            repository,
            key,
            entries,
        } => index::sign(&repository, &key, entries.as_deref()),
        Command::Install(args) => install::install(&args),
        Command::Bump(args) => bump::bump(&args),
        Command::Updates(args) => updates::updates(&args),
        Command::Catalog { source } => catalog::catalog(&source),
        Command::Trees(args) => trees::trees(&args),
    };

    if let Err(error) = result {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn show(sources: &Sources, package: &str, platform: Option<Platform>) -> Result<(), String> {
    let (graph, target) = evaluate(sources, package, platform)?;
    let package = graph
        .packages
        .get(&target)
        .ok_or_else(|| format!("{target} did not evaluate"))?;

    for (key, derivation) in graph.derivations_of(package) {
        println!("# {key}\n{derivation}");
    }

    Ok(())
}

const HELPER: &str = "/opt/rb/libexec/rb-helper";

fn store_error(error: rootbeer_store::Error) -> String {
    format!(
        "{error} (set the store up with `sudo rb-helper setup <group>`, or after a \
         crash let any `rb-helper` command recover it)"
    )
}

fn build(
    sources: &Sources,
    package: &str,
    is_verbose: bool,
    should_require_dependencies: bool,
    caches: &cache::Caches,
) -> Result<(), String> {
    let (graph, target) = evaluate(sources, package, None)?;
    let package = graph
        .packages
        .get(&target)
        .ok_or_else(|| format!("{target} did not evaluate"))?;

    setup::ensure()?;
    let root = Path::new(ROOT);
    let logs = root.join("var/log");
    let is_root = rustix::process::geteuid().is_root();
    if is_root {
        for directory in [Path::new(STORE_ROOT), &logs] {
            fs::create_dir_all(directory)
                .map_err(|error| format!("{}: {error}", directory.display()))?;
        }
    }

    let mut store = match is_root {
        true => Store::open(root),
        false => Store::open_read_only(root),
    }
    .map_err(store_error)?;
    let _held = store.hold().map_err(|error| error.to_string())?;

    let caches = caches.open();
    let mut resolver = Resolver {
        derivations: &graph.derivations,
        published: graph
            .packages
            .values()
            .map(|package| &package.build)
            .collect(),
        caches: &caches,
        store: &mut store,
        is_root,
        order: Vec::new(),
        seen: BTreeSet::new(),
    };

    for key in std::iter::once(&package.build).chain(&package.check) {
        resolver.resolve(key)?;
    }

    let Resolver {
        order,
        seen,
        published,
        ..
    } = resolver;
    if should_require_dependencies {
        let missing: Vec<_> = order
            .iter()
            .filter(|key| *key != &package.build && published.contains(key))
            .filter_map(|key| match graph.derivations.get(key) {
                Some(Derivation::Build(build)) => Some(format!("{}@{}", build.name, build.version)),
                _ => None,
            })
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "{target} needs dependencies that aren't in the store or a cache: {}",
                missing.join(", ")
            ));
        }
    }

    let mut references = BTreeMap::new();
    for key in &seen {
        present_references(&store, key, &mut references)?;
    }

    for key in &order {
        // Checks aren't outputs, so they run every time.
        if store
            .path(key)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            let found = store.references(key).map_err(|error| error.to_string())?;
            references.insert(key.clone(), found);
            continue;
        }

        let found = realize(
            &mut store,
            is_root,
            &graph.derivations,
            &references,
            key,
            is_verbose,
        )?;
        references.insert(key.clone(), found);
    }

    let Some(Derivation::Build(build)) = graph.derivations.get(&package.build) else {
        return Err(format!("{target} has no build derivation"));
    };

    let out = output_path(&package.build, &build.name, &build.version, "out");
    println!("{}", out.display());
    Ok(())
}

/// Realizes a derivation whose inputs the store has, logging to var/log, and
/// seals what it made. Returns the output's references.
pub(super) fn realize(
    store: &mut Store,
    is_root: bool,
    graph: &BTreeMap<Key, Derivation>,
    references: &BTreeMap<Key, BTreeSet<Key>>,
    key: &Key,
    is_verbose: bool,
) -> Result<BTreeSet<Key>, String> {
    let jobs = std::thread::available_parallelism().map_err(|error| error.to_string())?;

    // var/log is shared, so the name may be another user's link to a file
    let log = Path::new(ROOT).join("var/log").join(key.as_str());
    let file = match fs::remove_file(&log) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => File::options().write(true).create_new(true).open(&log),
    };

    let mut output = Output {
        log: file.map_err(|error| format!("{}: {error}", log.display()))?,
        terminal: is_verbose.then(io::stderr),
    };

    let mut request = Request {
        key,
        graph,
        references,
        jobs,
        log: &mut output,
    };

    let derivation = graph.get(key);
    eprintln!("realizing {key} {}", label(derivation));
    let found = rootbeer_sandbox::realize(&mut request)
        .map_err(|error| format!("{error}\nlog: {}", log.display()))?;

    let path = match derivation {
        Some(Derivation::Fetch(_)) => fetch_path(key),
        Some(Derivation::Build(build)) => output_path(key, &build.name, &build.version, "out"),
        Some(Derivation::Unpack(unpack)) => output_path(key, &unpack.name, &unpack.version, "out"),
        Some(Derivation::Extract(_)) => extract_path(key),
        Some(Derivation::Check(_)) | None => return Ok(found),
    };

    let entry = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{} has no entry name", path.display()))?;

    seal(store, is_root, key, entry, &found)?;
    Ok(found)
}

/// Registers a new output either as root or with the setuid helper.
fn seal(
    store: &mut Store,
    is_root: bool,
    key: &Key,
    entry: &str,
    references: &BTreeSet<Key>,
) -> Result<(), String> {
    if is_root {
        let builder = rustix::process::getuid().as_raw();
        store
            .seal(key, entry, builder, references)
            .map_err(|error| error.to_string())?;
        return Ok(());
    }

    let status = std::process::Command::new(HELPER)
        .args(["seal", key.as_str(), entry])
        .args(references.iter().map(Key::as_str))
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|error| format!("{HELPER}: {error}"))?;

    if !status.success() {
        return Err(format!("{HELPER} seal {key} {status}"));
    }

    Ok(())
}

/// Build output, logged and also shown with `--verbose`.
struct Output {
    log: File,
    terminal: Option<io::Stderr>,
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.log.write_all(bytes)?;
        if let Some(terminal) = &mut self.terminal {
            terminal.write_all(bytes)?;
        }

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.log.flush()
    }
}

struct Resolver<'a> {
    derivations: &'a BTreeMap<Key, Derivation>,
    published: BTreeSet<&'a Key>,
    caches: &'a [Cache],
    store: &'a mut Store,
    is_root: bool,
    order: Vec<Key>,
    seen: BTreeSet<Key>,
}

impl Resolver<'_> {
    fn resolve(&mut self, key: &Key) -> Result<(), String> {
        if !self.seen.insert(key.clone()) {
            return Ok(());
        }

        if self
            .store
            .path(key)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Ok(());
        }

        let derivations = self.derivations;
        let (named, dependencies) = match derivations.get(key) {
            Some(Derivation::Build(build)) => {
                let cache = match self.published.contains(key) {
                    true => cache::find(self.caches, &build.name, key)?,
                    false => None,
                };

                if let Some(cache) = cache {
                    return cache::install_into(
                        cache,
                        self.store,
                        self.is_root,
                        &build.name,
                        key,
                        None,
                    );
                }

                (
                    build.inputs.values().collect(),
                    build.dependencies.as_slice(),
                )
            }
            Some(Derivation::Check(check)) => (vec![&check.target], check.dependencies.as_slice()),
            Some(Derivation::Unpack(unpack)) => (vec![&unpack.source], [].as_slice()),
            Some(Derivation::Extract(extract)) => (vec![&extract.source], [].as_slice()),
            Some(Derivation::Fetch(_)) | None => (Vec::new(), [].as_slice()),
        };

        // pkg-config also reads the libraries a linked library links
        let indirect = linked_closure(derivations, dependencies);

        // A build can't see its runtime dependencies, but its output may
        // name them and its check runs with them
        let dependencies = dependencies.iter().map(|dependency| &dependency.key);

        for named in named.into_iter().chain(dependencies).chain(indirect.iter()) {
            self.resolve(named)?;
        }

        self.order.push(key.clone());
        Ok(())
    }
}

pub(super) fn present_references(
    store: &Store,
    key: &Key,
    references: &mut BTreeMap<Key, BTreeSet<Key>>,
) -> Result<(), String> {
    if references.contains_key(key)
        || store
            .path(key)
            .map_err(|error| error.to_string())?
            .is_none()
    {
        return Ok(());
    }

    let found = store.references(key).map_err(|error| error.to_string())?;
    for reference in &found {
        present_references(store, reference, references)?;
    }

    references.insert(key.clone(), found);
    Ok(())
}

fn label(derivation: Option<&Derivation>) -> String {
    match derivation {
        Some(Derivation::Build(build)) => format!("{}@{}", build.name, build.version),
        Some(Derivation::Check(check)) => format!("check {}", check.name),
        Some(Derivation::Unpack(unpack)) => format!("{}@{}", unpack.name, unpack.version),
        Some(Derivation::Extract(_)) => "extract".to_string(),
        Some(Derivation::Fetch(_)) | None => "fetch".to_string(),
    }
}

/// `name` or `name@version` on `platform`, defaulting to its default version.
/// A version may name a release line or a range.
pub(super) fn target(
    catalog: &Catalog,
    package: &str,
    platform: Platform,
) -> Result<Target, String> {
    let (name, version) = match package.split_once('@') {
        Some((name, asked)) => {
            let versions = catalog.versions(name, platform);
            (name, version::resolve(versions, asked).unwrap_or(asked))
        }
        None => {
            let version = catalog.default_version(package, platform).ok_or_else(|| {
                format!("{package} is not in the catalog or has no default version on {platform}")
            })?;
            (package, version)
        }
    };

    Ok(Target {
        name: name.to_string(),
        version: version.to_string(),
        platform,
    })
}

fn evaluate(
    sources: &Sources,
    package: &str,
    platform: Option<Platform>,
) -> Result<(Graph, Target), String> {
    let (catalog, hosts) = load(sources)?;
    let platform = match platform {
        Some(platform) => platform,
        None => this_platform().map_err(|error| format!("{error}; pass --platform"))?,
    };

    let target = target(&catalog, package, platform)?;
    let graph = catalog
        .evaluate(&hosts, std::slice::from_ref(&target))
        .map_err(|error| error.to_string())?;

    Ok((graph, target))
}

fn keys(sources: &Sources) -> Result<(), String> {
    let (catalog, hosts) = load(sources)?;
    let targets = catalog.targets();
    let graph = catalog
        .evaluate(&hosts, &targets)
        .map_err(|error| error.to_string())?;

    let mut out = std::io::stdout().lock();
    for target in targets {
        let package = graph
            .packages
            .get(&target)
            .ok_or_else(|| format!("{target} did not evaluate"))?;
        let Some(Derivation::Build(build)) = graph.derivations.get(&package.build) else {
            return Err(format!("{target} has no build derivation"));
        };

        let line = Line {
            name: target.name,
            version: target.version,
            platform: target.platform,
            key: package.build.clone(),
            check: package.check.clone(),
            build: build.clone(),
        };
        let json = serde_json::to_string(&line).map_err(|error| error.to_string())?;
        writeln!(out, "{json}").map_err(|error| error.to_string())?;
    }

    Ok(())
}

fn diff(base: &Path, head: &Path) -> Result<(), String> {
    let base = read_lines(base)?;
    let head = read_lines(head)?;

    for (id, line) in &head {
        let label = format!("{}@{} {}", line.name, line.version, line.platform);
        let Some(old) = base.get(id) else {
            println!("added {label}");
            continue;
        };

        // A build change always rekeys the check, so `check` is named only on its own.
        let reasons = if old.key != line.key {
            reasons(&old.build, &line.build)
        } else if old.check != line.check {
            vec!["check".to_string()]
        } else {
            continue;
        };

        // Identical builds under new keys mean the key encoding itself changed.
        if reasons.is_empty() {
            println!("changed {label}");
        } else {
            println!("changed {label}: {}", reasons.join(", "));
        }
    }

    for (id, line) in &base {
        if !head.contains_key(id) {
            println!("removed {}@{} {}", line.name, line.version, line.platform);
        }
    }

    Ok(())
}

type LineId = (String, String, Platform);

fn read_lines(path: &Path) -> Result<BTreeMap<LineId, Line>, String> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;

    let mut lines = BTreeMap::new();
    for (number, text) in text
        .lines()
        .enumerate()
        .filter(|(_, text)| !text.is_empty())
    {
        let at = format!("{}:{}", path.display(), number.saturating_add(1));
        let line: Line = serde_json::from_str(text).map_err(|error| format!("{at}: {error}"))?;

        let id = (line.name.clone(), line.version.clone(), line.platform);
        if lines.insert(id, line).is_some() {
            return Err(format!("{at}: duplicate name, version and platform"));
        }
    }

    Ok(lines)
}

/// The fields that differ, naming map entries (`env.CFLAGS`) and dependencies
/// (`dependencies.zlib`) so a cascade reads as the dependency that caused it.
fn reasons(old: &Build, new: &Build) -> Vec<String> {
    let (Ok(Value::Object(old)), Ok(Value::Object(new))) =
        (serde_json::to_value(old), serde_json::to_value(new))
    else {
        return vec!["build".to_string()];
    };

    let fields = old.keys().chain(new.keys()).collect::<BTreeSet<_>>();
    fields
        .into_iter()
        .filter(|field| old.get(*field) != new.get(*field))
        .flat_map(
            |field| match (entries(old.get(field)), entries(new.get(field))) {
                (Some(old), Some(new)) => old
                    .symmetric_difference(&new)
                    .map(|(name, _)| format!("{field}.{name}"))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                _ => vec![field.to_string()],
            },
        )
        .collect()
}

/// A map or a list of named entries as `(name, entry)` pairs. Omitted fields are
/// empty, so a first dependency or env var is still named.
fn entries(value: Option<&Value>) -> Option<BTreeSet<(String, String)>> {
    match value {
        None => Some(BTreeSet::new()),
        Some(Value::Object(map)) => Some(
            map.iter()
                .map(|(name, entry)| (name.clone(), entry.to_string()))
                .collect(),
        ),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| Some((item.get("name")?.as_str()?.to_string(), item.to_string())))
            .collect(),
        Some(_) => None,
    }
}

const LOCATE: &str = "Run from a catalog checkout or pass --catalog and --host";

fn load(sources: &Sources) -> Result<(Catalog, BTreeMap<Platform, Host>), String> {
    load_from(&sources.catalog, &sources.host).map_err(|error| format!("{error}. {LOCATE}"))
}

pub(super) fn load_from(
    directory: &Path,
    host: &Path,
) -> Result<(Catalog, BTreeMap<Platform, Host>), String> {
    let read = |path: &Path| {
        fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
    };

    let mut paths = fs::read_dir(directory)
        .and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.path()))
                .collect::<std::io::Result<Vec<_>>>()
        })
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    paths.retain(|path| path.extension().is_some_and(|extension| extension == "lua"));
    paths.sort();

    let files = paths
        .iter()
        .map(|path| Ok((path.display().to_string(), read(path)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let catalog = Catalog::parse_with_patches(
        files
            .iter()
            .map(|(file, text)| (file.as_str(), text.as_str())),
        &patches(directory)?,
    )
    .map_err(|error| error.to_string())?;

    let hosts = read(host)?;
    let hosts =
        Host::parse(&host.display().to_string(), &hosts).map_err(|error| error.to_string())?;

    Ok((catalog, hosts))
}

/// The `.patch` files each recipe keeps in a directory named after it, beside
/// its recipe file.
fn patches(catalog: &Path) -> Result<Patches, String> {
    let list = |directory: &Path| {
        fs::read_dir(directory)
            .and_then(|entries| {
                entries
                    .map(|entry| Ok(entry?.path()))
                    .collect::<std::io::Result<Vec<_>>>()
            })
            .map_err(|error| format!("{}: {error}", directory.display()))
    };

    let name = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .ok_or_else(|| format!("{} isn't named in UTF-8", path.display()))
    };

    let mut patches = Patches::new();
    for directory in list(catalog)? {
        if !directory.is_dir() {
            continue;
        }

        let mut files = BTreeMap::new();
        for path in list(&directory)? {
            if path
                .extension()
                .is_none_or(|extension| extension != "patch")
            {
                continue;
            }

            let diff = fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            files.insert(name(&path)?, diff);
        }

        patches.insert(name(&directory)?, files);
    }

    Ok(patches)
}

fn this_platform() -> Result<Platform, String> {
    parse_platform(&format!(
        "{}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS
    ))
}

fn parse_platform(name: &str) -> Result<Platform, String> {
    Platform::try_from(name.to_string()).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_recipe_reads_its_patches_from_the_directory_named_after_it() {
        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        fs::create_dir(&packages).unwrap();
        let recipe = format!(
            r#"return {{
                name = "fixed", description = "", homepage = "", default_license = "MIT",
                source = {{ url = "https://example.com/fixed.tar.gz", patches = {{ "main.patch" }} }},
                build = {{ backend = "custom", steps = {{}} }},
                platforms = {{ ["x86_64-linux"] = {{ default_version = "1" }} }},
                versions = {{ ["1"] = {{ digests = {{ ["x86_64-linux"] = "{}" }} }} }},
            }}"#,
            "0".repeat(64)
        );
        fs::write(packages.join("fixed.lua"), recipe).unwrap();
        let host = root.path().join("host.lua");
        fs::write(
            &host,
            r#"return { ["x86_64-linux"] = { system = "test" } }"#,
        )
        .unwrap();

        let error = load_from(&packages, &host).err().unwrap();
        assert!(error.ends_with("its patch main.patch isn't a file in fixed/"));

        fs::create_dir(packages.join("fixed")).unwrap();
        fs::write(packages.join("fixed/notes.txt"), "not a patch").unwrap();
        let diff = "--- a/main.c\n+++ b/main.c\n@@ -1 +1 @@\n-old\n+new\n";
        fs::write(packages.join("fixed/main.patch"), diff).unwrap();

        let (catalog, hosts) = load_from(&packages, &host).unwrap();
        let graph = catalog.evaluate(&hosts, &catalog.targets()).unwrap();
        let package = graph.packages.values().next().unwrap();
        let script = graph.derivations[&package.build].to_string();
        assert!(script.contains("+new"));
    }

    #[test]
    fn reasons_name_the_entries_that_changed() {
        let build = |fields: Value| -> Build {
            let mut build = json!({
                "name": "curl", "version": "8", "platform": "x86_64-linux", "sandbox": "linux-v1",
                "dependencies": [{ "key": "c".repeat(32), "name": "cmake", "kind": "build" }],
                "env": { "CFLAGS": "-O2", "RB_SYSTEM": "a" },
                "script": "make", "outputs": ["out"],
            });
            if let (Value::Object(build), Value::Object(fields)) = (&mut build, fields) {
                build.extend(fields);
            }
            serde_json::from_value(build).unwrap()
        };

        let old = build(json!({}));
        let new = build(json!({
            "inputs": { "source": "s".repeat(32) },
            "dependencies": [
                { "key": "c".repeat(32), "name": "cmake", "kind": "build" },
                { "key": "z".repeat(32), "name": "zlib", "kind": "linked" },
            ],
            "env": { "CFLAGS": "-O3", "RB_SYSTEM": "a" },
            "script": "make -j",
        }));
        assert_eq!(
            reasons(&old, &new),
            ["dependencies.zlib", "env.CFLAGS", "inputs.source", "script"]
        );
    }
}
