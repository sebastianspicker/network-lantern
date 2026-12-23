use clap::{Args, Parser, Subcommand};
use lantern_contracts::{Error, ErrorCategory, Result, exit};
use lantern_platform::{PROFILE_LIMIT, read_json};
use lantern_runtime::{profiles::ProfileStore, reports};
use serde_json::{Value, json};
use std::{path::PathBuf, process::ExitCode};

mod logging;

#[derive(Parser)]
#[command(
    name = "network-lantern",
    version,
    about = "Native network measurement, planning and saved-run inspection",
    long_about = "Network Lantern keeps planning separate from execution. --dry-run never resolves DNS, connects sockets, authorizes a helper or writes results. Throughput statuses: 0 success, 11 validation, 12 prerequisite, 13 connectivity, 14 partial failure, 15 total failure, 16 internal; interruption 130/143."
)]
struct Cli {
    /// Emit compact machine-readable JSON, including errors.
    #[arg(long, global = true)]
    json: bool,
    /// Log debug detail to stderr and run.log; NETWORK_LANTERN_LOG=error|warn|info|debug|trace sets the level.
    #[arg(short, long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Inspect local platform and engine availability without probes.
    Doctor,
    /// Basic diagnostics or the independent MTR-style trace suite.
    Path {
        #[command(subcommand)]
        command: PathCommand,
    },
    /// Native iperf3-compatible throughput suite.
    Throughput(Measurement),
    /// Ordered capability workflow; planning never executes children.
    Workflow {
        #[arg(value_enum)]
        name: Option<WorkflowName>,
        #[command(flatten)]
        options: Measurement,
    },
    /// Explicit local profile operations.
    Profiles {
        #[arg(long, default_value = ".iperf3/profiles.json")]
        store: PathBuf,
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// Inspect, compare and export saved evidence.
    Runs {
        #[command(subcommand)]
        command: RunCommand,
    },
    /// Windows tuning with verified backup and recovery.
    Tuning(Measurement),
    /// Privileged helper registration and status.
    Helper {
        #[command(subcommand)]
        command: HelperCommand,
    },
}
#[derive(Subcommand)]
enum PathCommand {
    Basic(Measurement),
    Trace(Measurement),
}
#[derive(clap::ValueEnum, Clone)]
enum WorkflowName {
    Triage,
    Path,
    Throughput,
    Baseline,
    WindowsTuning,
}
#[derive(Args)]
struct Measurement {
    /// Validate and print the complete plan without network or output writes.
    #[arg(long)]
    dry_run: bool,
    /// JSON configuration applied after the named profile.
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    profile: Option<String>,
    #[arg(long, default_value = ".iperf3/profiles.json")]
    profiles_file: PathBuf,
    /// Reject unknown configuration keys.
    #[arg(long)]
    strict: bool,
    /// Final JSON override layer; repeated matrix entries are preserved.
    #[arg(long, default_value = "{}")]
    settings: String,
    /// Throughput server or path host; resolved only during execution. The triage and
    /// baseline workflows use it for throughput only. A host name is probed over IPv4
    /// unless the settings select protocols or trace types.
    #[arg(long)]
    target: Option<String>,
    #[arg(long)]
    port: Option<u16>,
    /// Measured seconds per throughput test, excluding omission.
    #[arg(long)]
    duration: Option<u64>,
    #[arg(long)]
    omit: Option<u64>,
    #[arg(long)]
    protocol: Option<String>,
    #[arg(long)]
    single_test: bool,
    /// Planned-test budget; zero is unlimited and retries do not consume it.
    #[arg(long)]
    max_total_tests: Option<u64>,
    /// Explicitly include or exclude simultaneous TCP transmit/receive.
    #[arg(long,action=clap::ArgAction::Set)]
    bidirectional: Option<bool>,
    #[arg(long, default_value = "logs")]
    out: PathBuf,
    /// Refuse to execute unless the plan's reviewed operation hash matches (tuning plans).
    #[arg(long, value_name = "HASH")]
    expect_hash: Option<String>,
}
#[derive(Subcommand)]
enum ProfileCommand {
    List,
    Show {
        name: String,
    },
    Save {
        name: String,
        #[arg(long, required_unless_present = "file", conflicts_with = "file")]
        parameters: Option<String>,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    Delete {
        name: String,
    },
}
#[derive(Subcommand)]
enum RunCommand {
    List {
        #[arg(default_value = "logs")]
        directory: PathBuf,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Show {
        path: PathBuf,
        #[arg(long)]
        offset: Option<usize>,
        #[arg(long)]
        limit: Option<usize>,
    },
    Compare {
        baseline: PathBuf,
        current: PathBuf,
    },
    Export {
        path: PathBuf,
        destination: PathBuf,
    },
}
#[derive(Subcommand)]
enum HelperCommand {
    Status,
    Register,
    Remove,
}

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Could not start: {error}");
            return ExitCode::from(exit::FAILURE);
        }
    };
    let code = runtime.block_on(run());
    // Do not wait for a name lookup that a cancellation left behind.
    runtime.shutdown_background();
    code
}
async fn run() -> ExitCode {
    let arguments = std::env::args_os().collect::<Vec<_>>();
    let cli = match Cli::try_parse_from(&arguments) {
        Ok(cli) => cli,
        Err(error) => {
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                let failed = error
                    .print()
                    .is_err_and(|error| error.kind() != std::io::ErrorKind::BrokenPipe);
                return ExitCode::from(if failed { exit::FAILURE } else { exit::SUCCESS });
            }
            // Parsing failed, so only the raw arguments can identify the throughput command.
            let throughput = arguments
                .iter()
                .skip(1)
                .find(|a| !a.to_string_lossy().starts_with('-'))
                .is_some_and(|a| a == "throughput");
            if arguments.iter().any(|a| a == "--json") {
                emit(&json!({"error":Error::validation(error.to_string())}), true);
            } else {
                let _ = error.print();
            }
            return ExitCode::from(exit::for_error(throughput, ErrorCategory::Validation));
        }
    };
    let compact = cli.json;
    logging::init(cli.verbose);
    let throughput = matches!(cli.command, Command::Throughput(_));
    let (value, code) = match dispatch(cli.command).await {
        Ok(result) => result,
        Err(error) => {
            log::error!("{}", error.message);
            (
                json!({"error":error}),
                exit::for_error(throughput, error.category),
            )
        }
    };
    let complete = emit(&value, compact);
    ExitCode::from(if code == exit::SUCCESS && !complete {
        exit::FAILURE
    } else {
        code
    })
}
/// Prints the result and says whether that worked. A reader that stops early, such as
/// `head`, is no error.
fn emit(value: &Value, compact: bool) -> bool {
    match write_json(&mut std::io::stdout().lock(), value, compact) {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => {
            log::error!("the output is incomplete: {error}");
            false
        }
        _ => true,
    }
}
fn write_json(
    output: &mut impl std::io::Write,
    value: &Value,
    compact: bool,
) -> std::io::Result<()> {
    if compact {
        serde_json::to_writer(&mut *output, value)?;
    } else {
        serde_json::to_writer_pretty(&mut *output, value)?;
    }
    writeln!(output)?;
    output.flush()
}
/// Reports on stderr where a run is saved and, in a terminal, how far it is.
struct ProgressReport<'a> {
    manager: &'a lantern_runtime::manager::RunManager,
    out: &'a std::path::Path,
    terminal: bool,
    announced: bool,
    completed: u64,
}
impl ProgressReport<'_> {
    fn update(&mut self) {
        let Some(progress) = self.manager.snapshot() else {
            return;
        };
        let folder = self.out.join(&progress.run_id);
        if !self.announced && folder.is_dir() {
            self.announced = true;
            eprintln!("Results: {}", folder.display());
        }
        if self.terminal && progress.completed > self.completed {
            self.completed = progress.completed;
            eprintln!(
                "{}/{} measurements finished",
                progress.completed, progress.total
            );
        }
    }
}
async fn dispatch(command: Command) -> Result<(Value, u8)> {
    let value = match command {
        Command::Doctor => lantern_runtime::doctor().await,
        Command::Path { command } => {
            return match command {
                PathCommand::Basic(options) => measurement("path_basic", options, None).await,
                PathCommand::Trace(options) => measurement("path_trace", options, None).await,
            };
        }
        Command::Throughput(options) => return measurement("throughput", options, None).await,
        Command::Workflow { name, options } => {
            return measurement(
                "workflow",
                options,
                name.map(|name| match name {
                    WorkflowName::Triage => "triage",
                    WorkflowName::Path => "path",
                    WorkflowName::Throughput => "throughput",
                    WorkflowName::Baseline => "baseline",
                    WorkflowName::WindowsTuning => "windows_tuning",
                }),
            )
            .await;
        }
        Command::Tuning(options) => return measurement("tuning", options, None).await,
        Command::Helper { command } => {
            lantern_runtime::helper_operation(match command {
                HelperCommand::Status => "status",
                HelperCommand::Register => "register",
                HelperCommand::Remove => "remove",
            })
            .await?
        }
        Command::Profiles { store, command } => {
            let store = ProfileStore { path: store };
            match command {
                ProfileCommand::List => json!({"profiles":store.list()?}),
                ProfileCommand::Show { name } => store.get(&name)?,
                ProfileCommand::Save {
                    name,
                    parameters,
                    file,
                } => {
                    let parameters = if let Some(file) = file {
                        read_input(&file)?
                    } else {
                        parse_settings(parameters.as_deref().unwrap_or("{}"))?
                    };
                    store.save(&name, &parameters)?;
                    json!({"saved":name,"path":store.path})
                }
                ProfileCommand::Delete { name } => {
                    json!({"name":name,"deleted":store.delete(&name)?})
                }
            }
        }
        Command::Runs { command } => match command {
            RunCommand::List {
                directory,
                offset,
                limit,
            } => lantern_runtime::list_runs(&directory, offset, limit)?,
            RunCommand::Show {
                path,
                offset,
                limit,
            } => match (offset, limit) {
                (None, None) => json!(reports::read(&path)?),
                (offset, limit) => {
                    reports::read_page(&path, offset.unwrap_or(0), limit.unwrap_or(50))?
                }
            },
            RunCommand::Compare { baseline, current } => {
                reports::compare(&reports::read(&baseline)?, &reports::read(&current)?)
            }
            RunCommand::Export { path, destination } => {
                reports::export_file(&path, &destination)?;
                json!({"exported":destination})
            }
        },
    };
    Ok((value, exit::SUCCESS))
}
/// Reads a file named on the command line. A wrong name is invalid input.
fn read_input(path: &std::path::Path) -> Result<Value> {
    read_json(path, PROFILE_LIMIT).map_err(|error| {
        if path.exists() {
            error
        } else {
            Error::validation(error.message)
        }
    })
}
/// Refuses flags that the command would ignore. Settings from files only cause a warning,
/// because one file can serve several commands.
fn reject_unused_flags(kind: &str, plan: &Value, given: &[&str]) -> Result<()> {
    let command = plan["workflow"].as_str().unwrap_or(kind);
    let unused = given
        .iter()
        .filter(|flag| match command {
            "path" | "path_basic" | "path_trace" => **flag != "target",
            "tuning" | "windows_tuning" => true,
            _ => false,
        })
        .map(|flag| format!("--{}", flag.trim_end_matches("_secs").replace('_', "-")))
        .collect::<Vec<_>>();
    if unused.is_empty() {
        return Ok(());
    }
    Err(Error::validation(format!(
        "no effect on this command: {}",
        unused.join(", ")
    )))
}
fn parse_settings(text: &str) -> Result<Value> {
    if text.len() > PROFILE_LIMIT {
        return Err(Error::validation("Settings exceed 1 MiB"));
    }
    let value: Value = serde_json::from_str(text).map_err(|e| Error::validation(e.to_string()))?;
    if !value.is_object() {
        return Err(Error::validation("Settings must be a JSON object"));
    }
    Ok(value)
}
async fn measurement(
    kind: &str,
    options: Measurement,
    workflow: Option<&str>,
) -> Result<(Value, u8)> {
    let mut layers = Vec::new();
    if let Some(name) = options.profile {
        layers.push(
            ProfileStore {
                path: options.profiles_file,
            }
            .get(&name)?,
        );
    }
    if let Some(path) = options.config {
        layers.push(read_input(&path)?);
    }
    let mut explicit = parse_settings(&options.settings)?;
    let map = explicit.as_object_mut().unwrap();
    let mut given = Vec::new();
    for (key, value) in [
        ("target", options.target.map(Value::from)),
        ("port", options.port.map(Value::from)),
        ("duration_secs", options.duration.map(Value::from)),
        ("omit_secs", options.omit.map(Value::from)),
        ("protocol", options.protocol.map(Value::from)),
        ("max_total_tests", options.max_total_tests.map(Value::from)),
        ("bidirectional", options.bidirectional.map(Value::from)),
    ] {
        if let Some(value) = value {
            map.insert(key.into(), value);
            given.push(key);
        }
    }
    if options.single_test {
        map.insert("single_test".into(), json!(true));
        given.push("single_test");
    }
    layers.push(explicit);
    let mut request =
        json!({"capability":kind,"layers":layers,"strict":options.strict,"workflow":workflow});
    if let Some(hash) = &options.expect_hash {
        request["expected_operation_hash"] = json!(hash);
    }
    log::info!(
        "request accepted: capability={kind} strict={}",
        options.strict
    );
    let (request, local_warnings) = lantern_runtime::prepare_local_request(&request)?;
    let mut plan = lantern_runtime::plan_request(&request)?;
    reject_unused_flags(kind, &plan, &given)?;
    if options.dry_run {
        lantern_runtime::add_plan_warnings(&mut plan, local_warnings);
        return Ok((plan, exit::SUCCESS));
    }
    lantern_runtime::add_plan_warnings(&mut plan, local_warnings);
    for warning in plan["warnings"].as_array().into_iter().flatten() {
        log::warn!("{}", warning.as_str().unwrap_or_default());
    }
    let manager = lantern_runtime::manager::RunManager::default();
    let cancel = tokio_util::sync::CancellationToken::new();
    let signal_cancel = cancel.clone();
    let code = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(exit::CANCELLED));
    let signal_code = code.clone();
    #[cfg(unix)]
    let signal = tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt()).expect("SIGINT handler");
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
        // A handler would undo `nohup`, which has the process ignore hang-ups.
        let mut hangup = (!lantern_platform::hangup_ignored())
            .then(|| signal(SignalKind::hangup()).expect("SIGHUP handler"));
        let hung_up = async {
            match &mut hangup {
                Some(hangup) => hangup.recv().await,
                None => std::future::pending().await,
            }
        };
        let code = tokio::select! {
            _ = interrupt.recv() => exit::CANCELLED,
            _ = terminate.recv() => exit::TERMINATED,
            _ = hung_up => exit::HANGUP,
        };
        signal_code.store(code, std::sync::atomic::Ordering::SeqCst);
        signal_cancel.cancel();
        // The first signal saves what there is; a second one stops at once.
        tokio::select! { _ = interrupt.recv() => (), _ = terminate.recv() => () }
        std::process::exit(code.into());
    });
    #[cfg(not(unix))]
    let signal = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        signal_cancel.cancel();
        let _ = tokio::signal::ctrl_c().await;
        std::process::exit(signal_code.load(std::sync::atomic::Ordering::SeqCst).into());
    });
    let mut progress = ProgressReport {
        manager: &manager,
        out: &options.out,
        terminal: std::io::IsTerminal::is_terminal(&std::io::stderr()),
        announced: false,
        completed: 0,
    };
    let execution = lantern_runtime::execute_request_with_exit_code(
        &request,
        &options.out,
        &manager,
        &cancel,
        &code,
    );
    tokio::pin!(execution);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
    let result = loop {
        tokio::select! {
            result = &mut execution => break result,
            _ = tick.tick() => progress.update(),
        }
    };
    // A run can end before the first tick finds its folder.
    progress.update();
    signal.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_that_a_command_ignores_are_refused() {
        let check = |kind: &str, plan: Value, given: &[&str]| {
            reject_unused_flags(kind, &plan, given).map_err(|error| error.message)
        };
        assert!(check("path_basic", json!({}), &["target"]).is_ok());
        assert_eq!(
            check(
                "path_basic",
                json!({}),
                &["target", "port", "duration_secs"]
            )
            .unwrap_err(),
            "no effect on this command: --port, --duration"
        );
        assert!(check("tuning", json!({}), &["target"]).is_err());
        assert!(check("throughput", json!({}), &["max_total_tests"]).is_ok());
        let workflow = |name: &str| json!({"workflow":name});
        assert!(check("workflow", workflow("path"), &["single_test"]).is_err());
        assert!(check("workflow", workflow("triage"), &["single_test"]).is_ok());
        assert!(check("workflow", workflow("windows_tuning"), &["target"]).is_err());
    }

    #[test]
    fn a_missing_input_file_is_invalid_input() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .canonicalize()
            .unwrap()
            .join("missing.json");
        let error = read_input(&path).unwrap_err();
        assert_eq!(error.category, ErrorCategory::Validation);
        assert!(error.message.contains("missing.json"), "{}", error.message);
    }

    #[test]
    fn a_failed_write_is_reported() {
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(write_json(&mut Full, &json!({}), true).is_err());
        let mut output = Vec::new();
        write_json(&mut output, &json!({"a":1}), true).unwrap();
        assert_eq!(output, b"{\"a\":1}\n");
    }

    #[test]
    fn runs_show_defaults_to_full_read_and_accepts_page_options() {
        let full = Cli::try_parse_from(["network-lantern", "runs", "show", "report.csv"]).unwrap();
        assert!(matches!(
            full.command,
            Command::Runs {
                command: RunCommand::Show {
                    offset: None,
                    limit: None,
                    ..
                }
            }
        ));

        let page = Cli::try_parse_from([
            "network-lantern",
            "runs",
            "show",
            "report.csv",
            "--offset",
            "40",
            "--limit",
            "20",
        ])
        .unwrap();
        assert!(matches!(
            page.command,
            Command::Runs {
                command: RunCommand::Show {
                    offset: Some(40),
                    limit: Some(20),
                    ..
                }
            }
        ));
    }

    #[tokio::test]
    async fn runs_show_page_options_use_the_bounded_reader() {
        let dir =
            tempfile::tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let path = dir.path().join("report.csv");
        std::fs::write(&path, "id\n1\n2\n3\n").unwrap();
        let (value, code) = dispatch(Command::Runs {
            command: RunCommand::Show {
                path,
                offset: Some(1),
                limit: Some(1),
            },
        })
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(value["rows"][0]["id"], "2");
        assert_eq!(value["total"], 3);
        assert_eq!(value["has_more"], true);
    }
}
