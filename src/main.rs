mod machine;
mod mirror;
mod protocol;
mod remote;
mod sync;
mod worker;

use std::env;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

const ROUTER_ERROR: u8 = 125;

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--help"] || args == ["exec", "--help"] || args == ["machine", "--help"] {
        println!(
            "{}\n\n\
            RROUTE=auto (default) falls back locally before dispatch.\n\
            RROUTE=0 runs locally. RROUTE=1 requires remote execution.\n\
            RROUTE_HOST selects an SSH destination.\n\
            RROUTE_WORKER selects the worker executable (default: rroute).\n\n\
            The worker uses RROUTE_ROOT for the managed checkout hierarchy,\n\
            RROUTE_STATE for shared lock and ownership records (default: ~/.cache/rroute),\n\
            and RROUTE_SLOTS for the job limit (default: 2). RROUTE_CHECKOUT_WAIT\n\
            and RROUTE_SLOT_WAIT set the worker wait limits in seconds (300 and 20).\n\
            Use the same state directory and slot count for all workers on a host.\n\
            RROUTE_MBX selects the mirror cleanup executable (default: mbx).\n\n\
            Checkout sync requires Git and rsync 3 on both hosts.\n\
            --exclude PATH leaves a checkout-relative path out of sync.\n\
            --pull-check-logs copies target/check-logs/ after remote completion.\n\
            --no-wake attempts remote work without running the wake policy.\n\
            --replay-local allows automatic local replay if remote completion is lost.\n\n\
            Remote commands receive EOF on stdin. A remote signal exits with\n\
            128 plus its signal number. Commands see RROUTE_SIDE=local\n\
            or RROUTE_SIDE=remote. Nested invocations run in place.",
            usage()
        );
        return ExitCode::SUCCESS;
    }
    let result = if args == ["_worker"] {
        worker::serve()
            .map(|()| 0)
            .map_err(|error| error.to_string())
    } else if let [subcommand, rest @ ..] = args.as_slice()
        && subcommand == "_transfer"
    {
        worker::transfer(rest)
            .map(|()| 0)
            .map_err(|error| error.to_string())
    } else if let [subcommand, rest @ ..] = args.as_slice()
        && (subcommand == "machine" || subcommand == "_machine")
    {
        machine::dispatch(subcommand, rest).map(|()| 0)
    } else {
        route(&args)
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("rroute: {error}");
            ExitCode::from(ROUTER_ERROR)
        }
    }
}

fn route(args: &[OsString]) -> Result<u8, String> {
    let [exec, options @ ..] = args else {
        return Err(usage());
    };
    if exec != "exec" {
        return Err(usage());
    }
    let mut options = options;
    let mut local_only = false;
    let mut replay = false;
    let mut pull = false;
    let mut no_wake = false;
    let mut excludes = Vec::new();
    let argv = loop {
        options = match options {
            [separator, argv @ ..] if separator == "--" => break argv,
            [flag, rest @ ..] if flag == "--local-only" => {
                local_only = true;
                rest
            }
            [flag, rest @ ..] if flag == "--replay-local" => {
                replay = true;
                rest
            }
            [flag, rest @ ..] if flag == "--pull-check-logs" => {
                pull = true;
                rest
            }
            [flag, rest @ ..] if flag == "--no-wake" => {
                no_wake = true;
                rest
            }
            [flag, path, rest @ ..] if flag == "--exclude" && valid_exclude(path) => {
                excludes.push(path.clone());
                rest
            }
            _ => return Err(usage()),
        };
    };
    if argv.first().is_none_or(|program| program.is_empty()) {
        return Err(usage());
    }

    match env::var("RROUTE_SIDE") {
        Ok(side) if side == "local" => return direct(argv, "local"),
        Ok(side) if side == "remote" => {
            if local_only {
                return Err("command is local-only".into());
            }
            return direct(argv, "remote");
        }
        Ok(side) if side.is_empty() => {}
        Err(env::VarError::NotPresent) => {}
        _ => return Err("RROUTE_SIDE must be local or remote".into()),
    }

    let forced_remote = match env::var("RROUTE") {
        Ok(mode) if mode == "0" => return direct(argv, "local"),
        Ok(mode) if mode == "1" => true,
        Ok(mode) if mode == "auto" || mode.is_empty() => false,
        Err(env::VarError::NotPresent) => false,
        _ => return Err("RROUTE must be 0, 1, or auto".into()),
    };
    if local_only {
        if forced_remote {
            return Err("command is local-only".into());
        }
        return direct(argv, "local");
    }
    let Some(host) = setting("RROUTE_HOST") else {
        if forced_remote {
            return Err("remote execution requires RROUTE_HOST".into());
        }
        return direct(argv, "local");
    };
    match run_remote(&host, argv, &excludes, pull, no_wake) {
        Err(error)
            if !forced_remote
                && (matches!(error, remote::Failure::Prelaunch(_))
                    || replay && matches!(error, remote::Failure::Unknown(_))) =>
        {
            eprintln!("rroute: {}; running locally", error.message());
            direct(argv, "local")
        }
        result => result.map_err(remote::Failure::message),
    }
}

fn run_remote(
    host: &std::ffi::OsStr,
    argv: &[OsString],
    excludes: &[OsString],
    pull: bool,
    no_wake: bool,
) -> Result<u8, remote::Failure> {
    use remote::Failure::Prelaunch;
    let host = ssh_host(host).ok_or_else(|| Prelaunch("invalid SSH destination".into()))?;
    let checkout = sync::Checkout::discover().map_err(|error| Prelaunch(error.to_string()))?;
    let mut command = vec![checkout.cwd.clone()];
    command.extend_from_slice(argv);
    let request = protocol::encode_args(&command).map_err(|error| Prelaunch(error.to_string()))?;
    let acquire = checkout
        .acquire_request(!no_wake)
        .map_err(|error| Prelaunch(error.to_string()))?;
    let mut session = match remote::Session::acquire(&host, &acquire) {
        Err(error) if !no_wake && error.unreachable => {
            machine::reach(&host).map_err(Prelaunch)?;
            remote::Session::acquire(&host, &acquire)
        }
        result => result,
    }
    .map_err(|error| Prelaunch(error.message))?;
    let result = match session.inventory(&checkout.inventory()).and_then(|()| {
        checkout
            .upload(&host, &session.token, excludes)
            .map_err(|error| Prelaunch(format!("cannot upload checkout: {error}")))
    }) {
        Ok(()) => session.run(&request),
        Err(error) => Err(error),
    };
    if result.is_ok()
        && pull
        && let Err(error) = checkout.pull_logs(&host, &session.token)
    {
        eprintln!("rroute: cannot pull check logs: {error}");
    }
    session.release(result)
}

fn ssh_host(host: &std::ffi::OsStr) -> Option<OsString> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let host = host.as_bytes();
    if host.starts_with(b"-") || host.contains(&b'/') || host.iter().any(u8::is_ascii_whitespace) {
        return None;
    }
    let (user, address) = host.split_at(
        host.iter()
            .rposition(|&byte| byte == b'@')
            .map_or(0, |i| i + 1),
    );
    let address = address
        .strip_prefix(b"[")
        .and_then(|value| value.strip_suffix(b"]"))
        .unwrap_or(address);
    if address.is_empty() || address.contains(&b'[') || address.contains(&b']') {
        return None;
    }
    if address.contains(&b':') {
        let address = std::str::from_utf8(address).ok()?;
        let ip = address.split_once('%').map_or(address, |(ip, _)| ip);
        ip.parse::<std::net::Ipv6Addr>().ok()?;
    }
    Some(OsString::from_vec([user, address].concat()))
}

fn valid_exclude(path: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_bytes();
    bytes
        .strip_prefix(b"/")
        .unwrap_or(bytes)
        .split(|&byte| byte == b'/')
        .all(|component| !matches!(component, b"" | b"." | b".."))
}

fn usage() -> String {
    "usage: rroute exec [--local-only] [--no-wake] [--replay-local] [--exclude PATH] [--pull-check-logs] -- COMMAND [ARG]...\n       rroute machine status|wake\n       rroute machine setup ROOT SLOTS CACHE SHIM-DIR [TOOLS-DIR]...".into()
}

fn setting(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

fn direct(argv: &[OsString], side: &str) -> Result<u8, String> {
    let error = command(argv, side).exec();
    Err(format!("cannot launch {:?}: {error}", argv[0]))
}

fn command(argv: &[OsString], side: &str) -> Command {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).env("RROUTE_SIDE", side);
    command
}
