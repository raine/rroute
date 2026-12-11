mod machine;
mod mirror;
mod protocol;
mod remote;
mod routes;
mod rsync;
mod sync;
mod worker;

use std::collections::BTreeSet;
use std::env;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const ROUTER_ERROR: u8 = 125;

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--help"]
        || args == ["exec", "--help"]
        || args == ["run", "--help"]
        || args == ["machine", "--help"]
    {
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
            Checkout sync requires Git and rsync 3.1 or later in the 3.x series on both hosts.\n\
            Named routes are configured in rroute.toml at the Git checkout root.\n\
            --exclude PATH leaves a checkout-relative path out of sync.\n\
            --pull PATH copies a checkout-relative directory after remote completion.\n\
            --pull-check-logs copies target/check-logs/ after remote completion.\n\
            --no-wake attempts remote work without running the wake policy.\n\
            machine status is read-only. It exits 0 for a ready worker,\n\
            1 for confirmed SSH connection failure, or 125 for a probe error.\n\
            --replay-local allows automatic local replay if remote completion is lost.\n\n\
            Remote commands receive EOF on stdin. A remote signal exits with\n\
            128 plus its signal number. Commands see RROUTE_SIDE=local\n\
            or RROUTE_SIDE=remote. Nested exec invocations run in place.",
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
        machine::dispatch(subcommand, rest)
    } else {
        match args.as_slice() {
            [subcommand, rest @ ..] if subcommand == "exec" => exec(rest),
            [subcommand, rest @ ..] if subcommand == "run" => routes::run(rest),
            _ => Err(usage()),
        }
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("rroute: {error}");
            ExitCode::from(ROUTER_ERROR)
        }
    }
}

#[derive(Default)]
struct Invocation {
    argv: Vec<OsString>,
    remote_argv: Option<Vec<OsString>>,
    local_env: protocol::Environment,
    remote_env: protocol::Environment,
    local_cwd: Option<PathBuf>,
    checkout: Option<sync::Checkout>,
    local_only: Option<String>,
    replay: bool,
    retry_exit_codes: Vec<u8>,
    skip_pull_exit_codes: Vec<u8>,
    pull: BTreeSet<String>,
    no_wake: bool,
    excludes: Vec<OsString>,
}

enum Mode {
    NestedLocal,
    NestedRemote,
    Local,
    Automatic,
    Remote,
}

impl Mode {
    fn from_env() -> Result<Self, String> {
        match env::var("RROUTE_SIDE") {
            Ok(side) if side == "local" => return Ok(Self::NestedLocal),
            Ok(side) if side == "remote" => return Ok(Self::NestedRemote),
            Ok(side) if side.is_empty() => {}
            Err(env::VarError::NotPresent) => {}
            _ => return Err("RROUTE_SIDE must be local or remote".into()),
        }
        match env::var("RROUTE") {
            Ok(mode) if mode == "0" => Ok(Self::Local),
            Ok(mode) if mode == "1" => Ok(Self::Remote),
            Ok(mode) if mode == "auto" || mode.is_empty() => Ok(Self::Automatic),
            Err(env::VarError::NotPresent) => Ok(Self::Automatic),
            _ => Err("RROUTE must be 0, 1, or auto".into()),
        }
    }
}

fn exec(mut options: &[OsString]) -> Result<u8, String> {
    let mut invocation = Invocation::default();
    let argv = loop {
        options = match options {
            [separator, argv @ ..] if separator == "--" => break argv,
            [flag, rest @ ..] if flag == "--local-only" => {
                invocation.local_only = Some("command is local-only".into());
                rest
            }
            [flag, rest @ ..] if flag == "--replay-local" => {
                invocation.replay = true;
                rest
            }
            [flag, rest @ ..] if flag == "--pull-check-logs" => {
                invocation.pull.insert("target/check-logs".into());
                rest
            }
            [flag, path, rest @ ..] if flag == "--pull" => {
                let path = path
                    .to_str()
                    .and_then(mirror::pull_path)
                    .ok_or("invalid pull path")?;
                invocation.pull.insert(path.to_owned());
                rest
            }
            [flag, rest @ ..] if flag == "--no-wake" => {
                invocation.no_wake = true;
                rest
            }
            [flag, path, rest @ ..] if flag == "--exclude" && valid_exclude(path) => {
                invocation.excludes.push(path.clone());
                rest
            }
            _ => return Err(usage()),
        };
    };
    if argv.first().is_none_or(|program| program.is_empty()) {
        return Err(usage());
    }
    invocation.argv = argv.to_vec();
    invocation.execute(Mode::from_env()?)
}

impl Invocation {
    fn execute(&self, mode: Mode) -> Result<u8, String> {
        match mode {
            Mode::Local | Mode::NestedLocal => return self.direct("local"),
            Mode::NestedRemote => {
                if let Some(reason) = &self.local_only {
                    return Err(reason.clone());
                }
                return self.direct("remote");
            }
            Mode::Automatic | Mode::Remote => {}
        }

        let forced_remote = matches!(mode, Mode::Remote);
        if let Some(reason) = &self.local_only {
            if forced_remote {
                return Err(reason.clone());
            }
            if self.checkout.is_some() {
                eprintln!("rroute: {reason}; running locally");
            }
            return self.direct("local");
        }
        let Some(host) = setting("RROUTE_HOST") else {
            if forced_remote {
                return Err("remote execution requires RROUTE_HOST".into());
            }
            return self.direct("local");
        };
        match self.run_remote(&host) {
            Ok(remote::Completion::Exit(code))
                if !forced_remote && self.retry_exit_codes.contains(&code) =>
            {
                eprintln!("rroute: remote command exited {code}; running locally");
                self.direct("local")
            }
            Ok(remote::Completion::Exit(code)) => Ok(code),
            Ok(remote::Completion::Signal(signal)) => Ok(128 + signal),
            Err(error)
                if !forced_remote
                    && (matches!(error, remote::Failure::Prelaunch(_))
                        || self.replay && matches!(error, remote::Failure::Unknown(_))) =>
            {
                eprintln!("rroute: {}; running locally", error.message());
                self.direct("local")
            }
            Err(error) => Err(error.message()),
        }
    }

    fn run_remote(&self, host: &std::ffi::OsStr) -> Result<remote::Completion, remote::Failure> {
        use remote::Failure::Prelaunch;
        let host = ssh_host(host).ok_or_else(|| Prelaunch("invalid SSH destination".into()))?;
        let discovered;
        let checkout = if let Some(checkout) = &self.checkout {
            checkout
        } else {
            discovered =
                sync::Checkout::discover().map_err(|error| Prelaunch(error.to_string()))?;
            &discovered
        };
        let argv = self.remote_argv.as_ref().unwrap_or(&self.argv);
        let request = protocol::encode_run(&checkout.cwd, argv, &self.remote_env)
            .map_err(|error| Prelaunch(error.to_string()))?;
        let acquire = checkout
            .acquire_request(!self.no_wake)
            .map_err(|error| Prelaunch(error.to_string()))?;
        checkout
            .check_upload_rsync()
            .map_err(|error| Prelaunch(format!("cannot upload checkout: {error}")))?;
        let mut session = match remote::Session::acquire(&host, &acquire) {
            Err(error) if !self.no_wake && error.unreachable => {
                machine::reach(&host).map_err(Prelaunch)?;
                remote::Session::acquire(&host, &acquire)
            }
            result => result,
        }
        .map_err(|error| Prelaunch(error.message))?;
        let result = match session.inventory(&checkout.inventory()).and_then(|()| {
            checkout
                .upload(&host, &session.token, &self.excludes)
                .map_err(|error| Prelaunch(format!("cannot upload checkout: {error}")))
        }) {
            Ok(()) => session.run(&request),
            Err(error) => Err(error),
        };
        if result.as_ref().is_ok_and(|completion| match completion {
            remote::Completion::Exit(code) => !self.skip_pull_exit_codes.contains(code),
            remote::Completion::Signal(_) => true,
        }) {
            for path in &self.pull {
                if let Err(error) = checkout.pull(&host, &session.token, path) {
                    eprintln!("rroute: cannot pull {path}: {error}");
                }
            }
        }
        session.release(result)
    }

    fn direct(&self, side: &str) -> Result<u8, String> {
        let mut command = command(&self.argv, side);
        command.envs(&self.local_env);
        if let Some(cwd) = &self.local_cwd {
            command.current_dir(cwd);
        }
        let error = command.exec();
        Err(format!("cannot launch {:?}: {error}", self.argv[0]))
    }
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
    !bytes.contains(&0)
        && bytes
            .strip_prefix(b"/")
            .unwrap_or(bytes)
            .split(|&byte| byte == b'/')
            .all(|component| !matches!(component, b"" | b"." | b".."))
}

fn usage() -> String {
    "usage: rroute exec [--local-only] [--no-wake] [--replay-local] [--exclude PATH] [--pull PATH] [--pull-check-logs] -- COMMAND [ARG]...\n       rroute run [--no-wake] ROUTE [-- ARG...]\n       rroute machine status|wake\n       rroute machine setup ROOT SLOTS CACHE SHIM-DIR [TOOLS-DIR]...".into()
}

fn setting(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

fn command(argv: &[OsString], side: &str) -> Command {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).env("RROUTE_SIDE", side);
    command
}
