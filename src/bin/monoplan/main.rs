use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use env_logger::Env;
use getopts::Options;
use monodeps::config::Config;
use monodeps::context::Context;
use monodeps::path::PathInfo;

use self::config::PlanConfig;
use self::delta::{Delta, State};
use self::plan::Source;

mod config;
mod delta;
mod exec;
mod git;
mod plan;
mod verify;

#[derive(Debug, PartialEq)]
enum Command {
    Plan(Source),
    Verify(Vec<String>),
}

struct Args {
    command: Command,
    target: PathInfo,
    config: PathBuf,
    state: Option<PathBuf>,
    write_state: Option<PathBuf>,
    full: bool,
}

fn main() {
    env_logger::Builder::from_env(Env::default().default_filter_or("warn"))
        .format_timestamp(None)
        .format_target(false)
        .init();

    if let Err(err) = run() {
        eprintln!("{err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let Some(args) = parse_args(std::env::args().collect())? else {
        return Ok(());
    };

    let config = PlanConfig::load(&args.config)?;
    let monodeps_config = Path::new(&args.target.canonicalized).join(".monodeps.yaml");
    let monodeps_config = if monodeps_config.exists() {
        Config::new(&monodeps_config.to_string_lossy(), &args.target)?
    } else {
        Config::default()
    };
    let ctx = Context {
        target: args.target,
        config: monodeps_config,
        supported_roots: config.roots.clone(),
    };

    match args.command {
        Command::Plan(source) => {
            let delta = Delta {
                previous: args
                    .state
                    .as_deref()
                    .map(State::load)
                    .transpose()?
                    .flatten(),
                force_full: args.full,
                now: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            };
            let (plan, state) = plan::run(&ctx, &config, &source, &delta)?;

            if let (Some(path), Some(state)) = (&args.write_state, state) {
                state.write(path)?;
            }

            let mut stdout = std::io::stdout().lock();
            serde_json::to_writer(&mut stdout, &plan)?;
            writeln!(stdout)?;
        }
        Command::Verify(paths) => {
            let count = verify::run(&ctx, &config, &paths)?;
            eprintln!("verified {count} service(s)");
        }
    }

    Ok(())
}

// `None` if the invocation was fully handled (help, version)
fn parse_args(args: Vec<String>) -> Result<Option<Args>> {
    let mut opts = Options::new();
    opts.optopt("t", "target", "target directory to operate on", "DIR");
    opts.optopt(
        "c",
        "config",
        "configuration file [default: <target>/.monoplan.yaml]",
        "FILE",
    );
    opts.optopt("", "base", "git revision to plan changes against", "REF");
    opts.optflag("", "all", "plan all discovered services");
    opts.optopt(
        "",
        "state",
        "state of the last successful run for delta planning",
        "FILE",
    );
    opts.optopt("", "write-state", "write the state of this run", "FILE");
    opts.optflag("", "full", "force a full (non-delta) plan");
    opts.optflag("", "version", "print version");
    opts.optflag("h", "help", "show help");

    let matches = opts.parse(&args[1..])?;

    if matches.opt_present("h") {
        print!("{}", opts.usage(&usage(&args[0])));
        return Ok(None);
    }

    if matches.opt_present("version") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }

    let base = matches.opt_str("base");
    let all = matches.opt_present("all");
    let state = matches.opt_str("state").map(PathBuf::from);
    let write_state = matches.opt_str("write-state").map(PathBuf::from);
    let full = matches.opt_present("full");

    if base.is_none() && (state.is_some() || write_state.is_some() || full) {
        bail!("--state, --write-state and --full require 'plan --base'");
    }

    let command = match matches.free.first().map(String::as_str) {
        Some("plan") => {
            if matches.free.len() > 1 {
                bail!(
                    "unexpected arguments for 'plan': {}",
                    matches.free[1..].join(" ")
                );
            }
            match (base, all) {
                (Some(base), false) => Command::Plan(Source::Base(base)),
                (None, true) => Command::Plan(Source::All),
                _ => bail!("'plan' requires exactly one of --base or --all"),
            }
        }
        Some("verify") => {
            if base.is_some() || all {
                bail!("--base and --all are not supported for 'verify'");
            }
            Command::Verify(matches.free[1..].to_vec())
        }
        Some(unknown) => bail!("unknown command '{unknown}' [supported: plan, verify]"),
        None => bail!("missing command [supported: plan, verify]"),
    };

    let target = PathInfo::new(matches.opt_str("t").unwrap_or(".".to_owned()), "")?;
    let config = matches
        .opt_str("c")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&target.canonicalized).join(".monoplan.yaml"));

    Ok(Some(Args {
        command,
        target,
        config,
        state,
        write_state,
        full,
    }))
}

fn usage(exec: &str) -> String {
    format!(
        r#"Usage: {exec} COMMAND [OPTIONS]

monoplan plans CI pipeline jobs for a mono-repository. It determines the
affected services via monodeps and assigns jobs and metadata per service
based on the probe commands configured in .monoplan.yaml.

Commands:
    plan            print the plan as JSON (requires --base or --all);
                    with --state, plan only services affected by both
                    this branch and the base changes since that state
    verify [PATH..] check that all configured commands succeed for the
                    services owning PATH (default: all services)"#
    )
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::{Args, Command, parse_args};
    use crate::plan::Source;

    fn parse(args: &[&str]) -> Result<Args> {
        let args = std::iter::once("monoplan")
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect();
        Ok(parse_args(args)?.expect("command"))
    }

    #[test]
    fn commands() -> Result<()> {
        let base = parse(&["plan", "--base", "origin/main"])?;
        assert_eq!(
            Command::Plan(Source::Base("origin/main".to_owned())),
            base.command
        );
        assert!(base.config.ends_with(".monoplan.yaml"));
        assert!(base.state.is_none() && !base.full);

        let delta = parse(&[
            "plan",
            "--base",
            "x",
            "--state",
            "in",
            "--write-state",
            "out",
            "--full",
        ])?;
        assert_eq!(Some("in".into()), delta.state);
        assert_eq!(Some("out".into()), delta.write_state);
        assert!(delta.full);

        assert_eq!(
            Command::Plan(Source::All),
            parse(&["plan", "--all"])?.command
        );
        assert_eq!(
            Command::Verify(vec!["a".to_owned(), "b".to_owned()]),
            parse(&["verify", "a", "b"])?.command
        );
        Ok(())
    }

    #[test]
    fn invalid_commands() {
        let cases: [&[&str]; 9] = [
            &[],
            &["deploy"],
            &["plan"],
            &["plan", "--base", "x", "--all"],
            &["plan", "--all", "extra"],
            &["verify", "--all"],
            &["plan", "--all", "--state", "x"],
            &["plan", "--all", "--full"],
            &["verify", "--write-state", "x"],
        ];

        for args in cases {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
}
