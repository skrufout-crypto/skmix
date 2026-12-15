#![forbid(unsafe_code)]

use std::{error::Error, io, path::PathBuf, process::ExitCode};

use clap::{Parser, ValueEnum};
use skmix_config::{
    load, load_with_fallback, save_sports_template_atomic, AppConfig, ConfigStorageError, FrameRate,
};
use tracing::{debug, error, info};
use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{filter::LevelFilter, fmt, prelude::*, EnvFilter};

type AppResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Copy, ValueEnum)]
enum SportsRate {
    #[value(name = "50p")]
    Fps50,
    #[value(name = "60p")]
    Fps60,
}

#[derive(Parser)]
#[command(version, about = "SKMIX session configuration and startup checks")]
struct Cli {
    /// Load a TOML or JSON session, with .bak recovery. Defaults to built-in 1080p50.
    #[arg(long, group = "operation", value_name = "PATH")]
    config: Option<PathBuf>,

    /// Validate only this file, reporting every configuration error.
    #[arg(long, group = "operation", value_name = "PATH")]
    validate_config: Option<PathBuf>,

    /// Export a 1080p sports preset as commented TOML or JSON.
    #[arg(long, group = "operation", value_enum, requires = "out")]
    dump_default_config: Option<SportsRate>,

    /// Destination for --dump-default-config.
    #[arg(long, requires = "dump_default_config", value_name = "PATH")]
    out: Option<PathBuf>,

    /// Start without the graphical interface.
    #[arg(long)]
    headless: bool,

    /// Override the global `RUST_LOG` level. Target-specific directives still apply.
    #[arg(long, value_parser = ["trace", "debug", "info", "warn", "error"])]
    log_level: Option<String>,

    /// Write daily UTC logs to this directory.
    #[arg(long, value_name = "PATH", default_value = "logs")]
    log_dir: PathBuf,
}

fn init_logging(cli: &Cli) -> AppResult<WorkerGuard> {
    let mut filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env()
        .map_err(|_| "invalid RUST_LOG filter")?;
    if let Some(level) = &cli.log_level {
        filter = filter.add_directive(level.parse()?);
    }

    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("stream-app")
        .filename_suffix("log")
        .build(&cli.log_dir)?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let console = fmt::layer()
        .compact()
        .with_ansi(false)
        .with_writer(io::stdout);
    let file = fmt::layer().with_ansi(false).with_writer(writer);
    tracing_subscriber::registry()
        .with(filter)
        .with(console)
        .with(file)
        .try_init()?;
    Ok(guard)
}

fn run(cli: &Cli) -> AppResult<()> {
    debug!(
        headless = cli.headless,
        inputs = ?inputs::REQUESTED_FEATURES,
        outputs = ?outputs::REQUESTED_FEATURES,
        encode = ?encode::REQUESTED_FEATURES,
        "Requested build features"
    );
    if let (Some(rate), Some(out)) = (cli.dump_default_config, &cli.out) {
        let fps = match rate {
            SportsRate::Fps50 => FrameRate::Fps50,
            SportsRate::Fps60 => FrameRate::Fps60,
        };
        save_sports_template_atomic(out, fps)?;
        info!(fps = fps.fps_num(), "Wrote default configuration");
        return Ok(());
    }

    if let Some(path) = &cli.validate_config {
        let config = load(path)?;
        info!(fps = config.project.fps.fps_num(), "Configuration valid");
        return Ok(());
    }

    let (config, used_backup) = if let Some(path) = &cli.config {
        let loaded = load_with_fallback(path)?;
        (loaded.config, loaded.used_backup)
    } else {
        let config = AppConfig::default();
        config.validate().map_err(ConfigStorageError::Validation)?;
        (config, false)
    };
    // At this stage no devices, outputs or GUI are started. Log only selected metadata.
    info!(
        schema_version = config.schema_version,
        fps = config.project.fps.fps_num(),
        headless = cli.headless,
        used_backup,
        "Session configuration loaded"
    );
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Drop the guard on every return path to flush the file writer before exit.
    let _guard = match init_logging(&cli) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("Cannot initialize logging: {err}");
            return ExitCode::FAILURE;
        }
    };
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("Session checks failed");
            // CLI diagnostics must stay visible even when RUST_LOG disables tracing.
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}
