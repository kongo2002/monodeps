use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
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
mod github;
mod gitlab;
mod plan;
mod render;
mod verify;

#[derive(Debug, PartialEq)]
enum Command {
    Plan(Source),
    Verify(Vec<String>),
    // reads the plan from STDIN without a file
    Render {
        format: Format,
        jobs: Vec<String>,
        plan: Option<PathBuf>,
    },
}

#[derive(Debug, PartialEq)]
enum Format {
    Github,
    Gitlab,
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

    match args.command {
        Command::Plan(source) => {
            let ctx = context(args.target, &config)?;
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
            let ctx = context(args.target, &config)?;
            let count = verify::run(&ctx, &config, &paths)?;
            eprintln!("verified {count} service(s)");
        }
        Command::Render { format, jobs, plan } => {
            let content = match &plan {
                Some(path) => std::fs::read_to_string(path)
                    .with_context(|| format!("cannot read plan {}", path.display()))?,
                None => std::io::read_to_string(std::io::stdin())?,
            };
            let plan = serde_json::from_str(&content).context("invalid plan")?;
            let output = match format {
                Format::Github => github::render(&plan, &config, &jobs)?,
                Format::Gitlab => gitlab::render(&plan, &config, &jobs)?,
            };
            print!("{output}");
        }
    }

    Ok(())
}

fn context(target: PathInfo, config: &PlanConfig) -> Result<Context> {
    let monodeps_config = Path::new(&target.canonicalized).join(".monodeps.yaml");
    let monodeps_config = if monodeps_config.exists() {
        Config::new(&monodeps_config.to_string_lossy(), &target)?
    } else {
        Config::default()
    };

    Ok(Context {
        target,
        config: monodeps_config,
        supported_roots: config.roots.clone(),
    })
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
    opts.optmulti(
        "",
        "job",
        "render only the given job [default: all]",
        "NAME",
    );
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
    let jobs = matches.opt_strs("job");

    if base.is_none() && (state.is_some() || write_state.is_some() || full) {
        bail!("--state, --write-state and --full require 'plan --base'");
    }

    if !jobs.is_empty() && matches.free.first().is_none_or(|cmd| cmd != "render") {
        bail!("--job is only supported for 'render'");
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
        Some("render") => {
            if base.is_some() || all {
                bail!("--base and --all are not supported for 'render'");
            }
            let usage = "usage: render <github|gitlab> [--job NAME].. [PLAN]";
            let (format, plan) = match &matches.free[1..] {
                [format] => (format, None),
                [format, plan] => (format, Some(plan.into())),
                _ => bail!(usage),
            };
            let format = match format.as_str() {
                "github" => Format::Github,
                "gitlab" => Format::Gitlab,
                _ => bail!(usage),
            };
            Command::Render { format, jobs, plan }
        }
        Some(unknown) => bail!("unknown command '{unknown}' [supported: plan, verify, render]"),
        None => bail!("missing command [supported: plan, verify, render]"),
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
                    services owning PATH (default: all services)
    render gitlab [PLAN]
                    render a plan (default: STDIN) as GitLab child pipeline
    render github [PLAN]
                    render a plan (default: STDIN) as GitHub Actions matrices,
                    one per job"#
    )
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::{Args, Command, Format, parse_args};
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
        assert_eq!(
            Command::Render {
                format: Format::Gitlab,
                jobs: vec!["ci".to_owned(), "cd".to_owned()],
                plan: Some("plan.json".into()),
            },
            parse(&[
                "render",
                "gitlab",
                "--job",
                "ci",
                "--job",
                "cd",
                "plan.json"
            ])?
            .command
        );
        assert_eq!(
            Command::Render {
                format: Format::Github,
                jobs: vec![],
                plan: None,
            },
            parse(&["render", "github"])?.command
        );
        Ok(())
    }

    #[test]
    fn invalid_commands() {
        let cases: [&[&str]; 13] = [
            &[],
            &["deploy"],
            &["plan"],
            &["plan", "--base", "x", "--all"],
            &["plan", "--all", "extra"],
            &["verify", "--all"],
            &["plan", "--all", "--state", "x"],
            &["plan", "--all", "--full"],
            &["verify", "--write-state", "x"],
            &["render"],
            &["render", "bitbucket"],
            &["render", "gitlab", "--all"],
            &["plan", "--all", "--job", "ci"],
        ];

        for args in cases {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
}
