use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::apply;
use crate::drv::profile;
use rootbeer_core::env::{DEFAULT, USER};
use rootbeer_core::Update;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Packages to update, or every package. A pinned version or release line
    /// still holds
    pub names: Vec<String>,

    /// Configuration profile input, as for `rb apply --profile`
    #[arg(short = 'p', long)]
    pub profile: Option<String>,
}

/// The configuration applies only when it declares a named package, so
/// updating an `rb use` package doesn't run its commands.
pub fn run(args: Args, lua_dir: Option<&PathBuf>) -> Result<(), String> {
    let names = args.names.into_iter().collect::<BTreeSet<_>>();
    let used = profile::packages(USER)?;

    if rootbeer_core::script_path().exists() {
        let update = match names.is_empty() {
            true => Update::Everything,
            false => Update::Only(names.clone()),
        };

        let apply_args = apply::Args {
            profile: args.profile,
            ..apply::Args::default()
        };
        let config = apply::plan(&apply_args, update, lua_dir);
        let declared = config.declared()?;
        check_installed(&names, &[&declared, &used])?;

        match touches(&names, &declared) {
            true => apply::apply(config, &apply_args),
            false => eprintln!("skipping the configuration, which declares none of these"),
        }
    } else {
        check_installed(&names, &[&used])?;
    }

    if touches(&names, &used) {
        profile::update(&names)?;
    }

    Ok(())
}

/// With nothing managing rootbeer yet, it goes into the user profile.
pub fn self_update(lua_dir: Option<&PathBuf>) -> Result<(), String> {
    let is_managed = profile::packages(USER)?.contains("rootbeer")
        || profile::packages(DEFAULT)?.contains("rootbeer");
    if !is_managed {
        return profile::install_rootbeer();
    }

    let args = Args {
        names: vec!["rootbeer".to_string()],
        profile: None,
    };
    run(args, lua_dir)
}

/// With no names, everything in `installed` moves.
fn touches(names: &BTreeSet<String>, installed: &BTreeSet<String>) -> bool {
    match names.is_empty() {
        true => !installed.is_empty(),
        false => names.iter().any(|name| installed.contains(name)),
    }
}

fn check_installed(names: &BTreeSet<String>, places: &[&BTreeSet<String>]) -> Result<(), String> {
    let is_installed = |name: &&String| places.iter().any(|place| place.contains(*name));
    match names.iter().find(|name| !is_installed(name)) {
        Some(name) => Err(format!(
            "{name} isn't in your configuration or your user profile"
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_installed_nowhere_is_an_error() {
        let set = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let declared: BTreeSet<String> = set(&["neovim"]);
        let used = set(&["jq"]);
        assert!(check_installed(&set(&["neovim", "jq"]), &[&declared, &used]).is_ok());
        assert_eq!(
            check_installed(&set(&["jq", "ripgrep"]), &[&declared, &used]),
            Err("ripgrep isn't in your configuration or your user profile".to_string())
        );
    }
}
