mod host;
mod log;
mod remote;

use anyhow::{Context, Result, bail};
use clap::Parser;
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(version, about = "Deploy a directory to a UTCS Linux host and run a bash script there", long_about = None)]
struct Args {
    /// Path to the bash script to run on the remote host (piped over ssh)
    service_script: PathBuf,

    #[arg(short, long)]
    user: String,

    #[arg(short, long)]
    local_dir: PathBuf,

    #[arg(short, long)]
    remote_dir: String,

    /// Defaults to <local-dir>/logs
    #[arg(long)]
    log_dir: Option<PathBuf>,

    #[arg(short, long, default_value = "deploy")]
    prefix: String,

    /// Use this host instead of the least-loaded host
    #[arg(long)]
    host: Option<String>,

    /// Remove remote files that are not in the local dir
    #[arg(long, default_value_t = false)]
    delete: bool,

    /// Print each path rsync changes
    #[arg(long, default_value_t = false)]
    changes: bool,
}

fn run(args: Args) -> Result<i32> {
    if !args.service_script.is_file() {
        bail!("service script not found: {}", args.service_script.display());
    }
    let script = fs::read(&args.service_script)
        .with_context(|| format!("reading {}", args.service_script.display()))?;
    if !args.local_dir.is_dir() {
        bail!("local dir not found: {}", args.local_dir.display());
    }

    let log_dir = args
        .log_dir
        .clone()
        .unwrap_or_else(|| args.local_dir.join("logs"));
    fs::create_dir_all(&log_dir)?;
    // Name the log before sync so the path is fixed, but create the file after
    // sync so this run's log is not part of the copy.
    let log_path = log::name_log(&log_dir, &args.prefix);

    let (host, chosen) = if let Some(host) = args.host.clone() {
        (host, None)
    } else {
        let choice = host::choose(&args.user, &args.local_dir, &args.remote_dir)?;
        let host = choice.fqdn.clone();
        (host, Some(choice))
    };
    println!("User: {}", args.user);
    println!("Host: {host}");
    if let Some(choice) = &chosen {
        println!("Name: {}", choice.name);
        println!("Load: {:.2}", choice.load);
        println!("Users: {}", choice.users);
        println!("Reused: {}", choice.reused);
    }

    let exclude = remote::log_exclude(&args.local_dir, &log_dir);
    let n = remote::sync_dir(
        &args.user,
        &host,
        &args.local_dir,
        &args.remote_dir,
        args.delete,
        exclude.as_deref(),
        args.changes,
    )?;
    if n > 0 {
        println!("updated {n} path(s)");
    } else {
        println!("remote tree already matches");
    }

    if let Err(e) = host::remember(&args.user, &args.local_dir, &args.remote_dir, &host) {
        eprintln!("warning: could not remember host: {e:#}");
    }

    println!("Log path: {}", log_path.display());
    let log = File::create(&log_path)?;
    remote::run_script(&args.user, &host, &args.remote_dir, &script, log)
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => ExitCode::from(code.clamp(1, 255) as u8),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
