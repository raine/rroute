mod protocol;
mod remote;
mod worker;

use std::env;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

const ROUTER_ERROR: u8 = 125;

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--help"] || args == ["exec", "--help"] {
        println!(
            "{}\n\n\
            RROUTE=auto (default) falls back locally before dispatch.\n\
            RROUTE=0 runs locally. RROUTE=1 requires remote execution.\n\
            RROUTE_HOST selects an SSH destination.\n\
            RROUTE_MIRROR selects an absolute, pre-staged directory on the worker.\n\
            RROUTE_WORKER selects the worker executable (default: rroute).\n\n\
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
    let (local_only, argv) = match args {
        [exec, separator, argv @ ..] if exec == "exec" && separator == "--" => (false, argv),
        [exec, flag, separator, argv @ ..]
            if exec == "exec" && flag == "--local-only" && separator == "--" =>
        {
            (true, argv)
        }
        _ => return Err(usage()),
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
    let request = match protocol::encode_args(argv) {
        Ok(request) => request,
        Err(error) if forced_remote => return Err(error.to_string()),
        Err(error) => {
            eprintln!("rroute: {error}; running locally");
            return direct(argv, "local");
        }
    };
    let mirror = setting("RROUTE_MIRROR");
    let session = match mirror {
        Some(mirror) => remote::Session::acquire(&host, &mirror),
        None => Err("remote execution requires RROUTE_MIRROR".into()),
    };
    match session {
        Ok(mut session) => {
            let result = session.run(&request);
            session.release(result)
        }
        Err(error) if forced_remote => Err(error),
        Err(error) => {
            eprintln!("rroute: {error}; running locally");
            direct(argv, "local")
        }
    }
}

fn usage() -> String {
    "usage: rroute exec [--local-only] -- COMMAND [ARG]...".into()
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
