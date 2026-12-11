use crate::{Invocation, Mode, mirror, protocol, sync::Checkout};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::{env, fs};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    routes: BTreeMap<String, Route>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    argv: Vec<String>,
    remote_argv: Option<Vec<String>>,
    prepare: Option<Vec<String>>,
    #[serde(default)]
    cwd: Cwd,
    #[serde(default)]
    forward_env: Vec<String>,
    #[serde(default)]
    forward_env_prefixes: Vec<String>,
    #[serde(default)]
    remote_env: BTreeMap<String, String>,
    #[serde(default)]
    replay_local: bool,
    #[serde(default)]
    retry_exit_codes: Vec<u8>,
    #[serde(default)]
    excludes: Vec<String>,
    #[serde(default)]
    pull: Vec<String>,
    #[serde(default)]
    skip_pull_exit_codes: Vec<u8>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Cwd {
    #[default]
    Caller,
    Root,
    RootOnly,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Prepared {
    local_only: Option<String>,
    env: BTreeMap<String, String>,
}

pub fn run(mut args: &[OsString]) -> Result<u8, String> {
    let mut no_wake = false;
    while let [flag, rest @ ..] = args {
        if flag != "--no-wake" {
            break;
        }
        no_wake = true;
        args = rest;
    }
    let (name, args) = match args {
        [name] => (name, &[][..]),
        [name, separator, args @ ..] if separator == "--" => (name, args),
        _ => return Err(crate::usage()),
    };
    let name = name.to_str().ok_or_else(crate::usage)?;
    let mode = Mode::from_env()?;
    if matches!(mode, Mode::NestedLocal | Mode::NestedRemote) {
        return Err("named routes must be launched from the client".into());
    }
    let mut checkout = Checkout::discover().map_err(|error| error.to_string())?;
    let path = checkout.root.join("rroute.toml");
    let source =
        fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut config: Config = toml::from_slice(&source)
        .map_err(|error| format!("invalid {}: {error}", path.display()))?;
    let route = config
        .routes
        .remove(name)
        .ok_or_else(|| format!("unknown route {name:?}"))?;
    let pull = route
        .pull
        .iter()
        .map(|path| {
            mirror::pull_path(path)
                .map(str::to_owned)
                .ok_or("invalid route pull path")
        })
        .collect::<Result<_, _>>()?;
    route.validate()?;
    let prepared = route.prepare(&checkout.root, args)?;
    let mut local_only = prepared.local_only;
    let mut local_cwd = None;
    match route.cwd {
        Cwd::Root => {
            checkout.cwd = ".".into();
            local_cwd = Some(checkout.root.clone());
        }
        Cwd::RootOnly if checkout.cwd != "." && local_only.is_none() => {
            local_only = Some("route requires the checkout root for remote execution".into());
        }
        _ => {}
    }
    let local_env: BTreeMap<OsString, OsString> = prepared
        .env
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    let mut remote_env: BTreeMap<_, _> = env::vars_os()
        .filter(|(key, _)| {
            protocol::valid_env_name(key)
                && (route.forward_env.iter().any(|name| key == name.as_str())
                    || route
                        .forward_env_prefixes
                        .iter()
                        .any(|prefix| key.as_bytes().starts_with(prefix.as_bytes())))
        })
        .collect();
    remote_env.extend(
        route
            .remote_env
            .into_iter()
            .map(|(key, value)| (key.into(), value.into())),
    );
    remote_env.extend(local_env.clone());
    let with_args = |argv: Vec<String>| {
        argv.into_iter()
            .map(OsString::from)
            .chain(args.iter().cloned())
            .collect()
    };
    Invocation {
        argv: with_args(route.argv),
        remote_argv: route.remote_argv.map(with_args),
        local_env,
        remote_env,
        local_cwd,
        checkout: Some(checkout),
        local_only,
        replay: route.replay_local,
        retry_exit_codes: route.retry_exit_codes,
        excludes: route.excludes.into_iter().map(OsString::from).collect(),
        skip_pull_exit_codes: route.skip_pull_exit_codes,
        pull,
        no_wake,
    }
    .execute(mode)
}

impl Route {
    fn validate(&self) -> Result<(), String> {
        for argv in [
            Some(&self.argv),
            self.remote_argv.as_ref(),
            self.prepare.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if argv.first().is_none_or(|program| program.is_empty())
                || argv.iter().any(|arg| arg.as_bytes().contains(&0))
            {
                return Err(
                    "route commands require a nonempty executable and NUL-free arguments".into(),
                );
            }
        }
        for name in &self.forward_env {
            if !protocol::valid_env_name(name.as_ref()) {
                return Err(format!("invalid forwarded environment name {name:?}"));
            }
        }
        for prefix in &self.forward_env_prefixes {
            if prefix.is_empty() || prefix.contains(['=', '\0']) || prefix.starts_with("RROUTE_") {
                return Err(format!("invalid forwarded environment prefix {prefix:?}"));
            }
        }
        for (key, value) in &self.remote_env {
            protocol::validate_env(key.as_ref(), value.as_ref())
                .map_err(|error| error.to_string())?;
        }
        if self
            .excludes
            .iter()
            .any(|path| !crate::valid_exclude(path.as_ref()))
        {
            return Err("invalid route exclude path".into());
        }
        Ok(())
    }

    fn prepare(&self, root: &Path, args: &[OsString]) -> Result<Prepared, String> {
        let Some(argv) = &self.prepare else {
            return Ok(Prepared::default());
        };
        // Resolve relative executables against the same directory as the hook's inputs.
        let program = if argv[0].contains('/') {
            root.join(&argv[0])
        } else {
            argv[0].clone().into()
        };
        let mut command = Command::new(program);
        let output = command
            .args(&argv[1..])
            .args(args)
            .current_dir(root)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| format!("cannot launch route prepare: {error}"))?;
        if !output.status.success() {
            return Err(format!("route prepare failed: {}", output.status));
        }
        let prepared: Prepared = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("invalid route prepare JSON: {error}"))?;
        if prepared
            .local_only
            .as_ref()
            .is_some_and(|reason| reason.trim().is_empty())
        {
            return Err("route prepare local_only reason must be nonempty".into());
        }
        for (key, value) in &prepared.env {
            protocol::validate_env(key.as_ref(), value.as_ref())
                .map_err(|error| error.to_string())?;
        }
        Ok(prepared)
    }
}
