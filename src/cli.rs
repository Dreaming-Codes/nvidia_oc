use crate::{get_acoustic_temperature, get_acoustic_temperature_range, Config, Sets};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{generate, Generator, Shell};
use nvml_wrapper::Nvml;
use std::io;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    /// Path to the config file
    #[arg(
        short,
        long,
        help = "Startup profile for checking or applying (default /etc/nvidia_oc.json)"
    )]
    file: Option<std::path::PathBuf>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    #[command(
        about = "Check a startup profile without elevation or GPU access",
        after_help = "To check a different profile, run nvidia_oc --file PATH check."
    )]
    Check,
    /// Sets GPU parameters like frequency offset and power limit
    Set(SetArgs),
    /// Gets GPU parameters
    Get {
        /// GPU index
        #[arg(short, long)]
        index: u32,
    },
    /// Generate shell completion script
    Completion {
        /// The shell to generate the script for
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(clap::Args, Debug)]
struct SetArgs {
    #[arg(short, long, help = "GPU index")]
    index: u32,
    /// Request core and memory offsets only in P-state 0 and verify driver readback.
    /// Cannot be combined with GPU-wide settings.
    #[arg(long)]
    p0_only: bool,
    #[command(flatten)]
    sets: Sets,
}

impl SetArgs {
    fn settings(&self) -> Sets {
        Sets {
            p0_only: self.p0_only,
            ..self.sets
        }
    }
}

pub fn run() {
    execute(
        Cli::parse(),
        || escalate_permissions().expect("Failed to escalate permissions"),
        || Nvml::init().expect("Failed to initialize NVML"),
    );
}

fn execute(cli: Cli, elevate: impl FnOnce(), init_nvml: impl FnOnce() -> Nvml) {
    match &cli.command {
        Some(Commands::Set(args)) => {
            let sets = args.settings();
            if let Err(message) = sets.validate() {
                clap::Error::raw(
                    clap::error::ErrorKind::ArgumentConflict,
                    format!("{message}\n"),
                )
                .exit();
            }
            elevate();

            sudo2::escalate_if_needed()
                .or_else(|_| sudo2::doas())
                .or_else(|_| sudo2::pkexec())
                .expect("Failed to escalate privileges");

            let nvml = init_nvml();

            let mut device = nvml.device_by_index(args.index).expect("Failed to get GPU");

            sets.apply(&mut device, |_| {});
            println!("Successfully set GPU parameters.");
        }
        Some(Commands::Get { index }) => {
            let nvml = init_nvml();
            let device = nvml.device_by_index(*index).expect("Failed to get GPU");

            let freq_offset = device.gpc_clock_vf_offset();
            match freq_offset {
                Ok(freq_offset) => println!("GPU core clock offset: {} MHz", freq_offset),
                Err(e) => eprintln!("Failed to get GPU core clock offset: {:?}", e),
            }

            let mem_offset = device.mem_clock_vf_offset();
            match mem_offset {
                Ok(mem_offset) => println!("GPU memory clock offset: {} MHz", mem_offset),
                Err(e) => eprintln!("Failed to get GPU memory clock offset: {:?}", e),
            }

            let power_limit = device.enforced_power_limit();
            match power_limit {
                Ok(power_limit) => println!("GPU power limit: {} W", power_limit / 1000),
                Err(e) => eprintln!("Failed to get GPU power limit: {:?}", e),
            }

            let power_constraints = device.power_management_limit_constraints();
            match power_constraints {
                Ok(constraints) => println!(
                    "GPU power limit range: {}-{} W",
                    constraints.min_limit / 1000,
                    constraints.max_limit / 1000
                ),
                Err(e) => eprintln!("Failed to get GPU power limit constraints: {:?}", e),
            }

            // Target temperature (acoustic limit)
            match get_acoustic_temperature(&device) {
                Some(temp) => println!("Target temperature (acoustic): {}°C", temp),
                None => eprintln!("Failed to get target temperature (not supported or not set)"),
            }

            let (min_temp, max_temp) = get_acoustic_temperature_range(&device);
            match (min_temp, max_temp) {
                (Some(min), Some(max)) => {
                    println!("Target temperature range: {}°C - {}°C", min, max)
                }
                _ => eprintln!("Failed to get target temperature range (not supported)"),
            }
        }
        None | Some(Commands::Check) => {
            let path = cli.file.unwrap_or_else(|| "/etc/nvidia_oc.json".into());
            let check = matches!(cli.command, Some(Commands::Check));
            let must_reopen = !check && !sudo2::running_as_root();
            let (config, warnings) = read_startup_profile(&path, must_reopen)
                .and_then(|config| prepare_startup_profile(config, check))
                .unwrap_or_else(|message| {
                    eprintln!("Cannot use {}. {message}", path.display());
                    std::process::exit(1);
                });
            if check {
                println!(
                    "Startup profile passed offline validation. Hardware limits were not checked."
                );
                return;
            }

            elevate();
            for warning in &warnings {
                eprintln!("{warning}");
            }
            let nvml = init_nvml();

            for (index, sets) in config.sets {
                let mut device = nvml.device_by_index(index).expect("Failed to get GPU");
                sets.apply(&mut device, |_| {});
            }
            if warnings.is_empty() {
                println!("Successfully set GPU parameters.");
            } else {
                println!("Applied GPU settings except for incomplete clock ranges.");
            }
        }
        Some(Commands::Completion { shell }) => {
            generate_completion_script(*shell);
        }
    }
}

fn read_startup_profile(path: &std::path::Path, must_reopen: bool) -> Result<Config, String> {
    if must_reopen && !path.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Applying with elevation requires a regular profile file. Save the input to disk first.".into());
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    serde_json::from_reader(io::BufReader::new(file)).map_err(|e| e.to_string())
}

fn skip_incomplete_ranges(config: &mut Config) -> Vec<String> {
    let mut warnings = Vec::new();
    config.sets.retain(|index, settings| {
        if settings.p0_only {
            return true;
        }
        for (domain, min, max) in [
            ("core", &mut settings.min_clock, &mut settings.max_clock),
            ("memory", &mut settings.min_mem_clock, &mut settings.max_mem_clock),
        ] {
            if min.is_some() != max.is_some() {
                warnings.push(format!(
                    "GPU {index}: skipping incomplete {domain} clock range. Set both limits or remove both."
                ));
                *min = None;
                *max = None;
            }
        }
        *settings != Sets::default()
    });
    warnings.sort_unstable();
    warnings
}

fn prepare_startup_profile(
    mut config: Config,
    check: bool,
) -> Result<(Config, Vec<String>), String> {
    let warnings = if check {
        Vec::new()
    } else {
        skip_incomplete_ranges(&mut config)
    };
    if !warnings.is_empty() && config.sets.is_empty() {
        return Err(format!(
            "{}\nNo settings remain after skipping incomplete clock ranges.",
            warnings.join("\n")
        ));
    }
    let mut invalid = Vec::new();
    for (&index, settings) in &config.sets {
        if let Err(message) = settings.validate() {
            invalid.push((index, message));
        }
    }
    if invalid.is_empty() {
        return Ok((config, warnings));
    }
    invalid.sort_unstable();
    Err(invalid
        .into_iter()
        .map(|(index, message)| format!("GPU {index}: {message}"))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn escalate_permissions() -> Result<(), Box<dyn std::error::Error>> {
    if sudo2::running_as_root() {
        return Ok(());
    }

    if which::which("sudo").is_ok() {
        sudo2::escalate_if_needed()?;
    } else if which::which("doas").is_ok() {
        sudo2::doas()?;
    } else if which::which("pkexec").is_ok() {
        sudo2::pkexec()?;
    } else {
        return Err("Please install sudo, doas or pkexec and try again. Alternatively, run the program as root.".into());
    }

    Ok(())
}

fn generate_completion_script<G: Generator>(gen: G) {
    let mut cmd = Cli::command();
    let name = cmd.get_name().to_string();
    generate(gen, &mut cmd, name, &mut io::stdout());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_sets(args: &[&str]) -> Sets {
        let cli =
            Cli::try_parse_from(["nvidia_oc", "set", "--index", "0"].iter().chain(args)).unwrap();
        let Some(Commands::Set(args)) = cli.command else {
            unreachable!()
        };
        args.settings()
    }

    #[test]
    fn offline_check_never_escalates_or_loads_nvml() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/example_config.json");
        let cli = Cli::try_parse_from(["nvidia_oc", "--file", path, "check"]).unwrap();
        execute(
            cli,
            || panic!("requested elevation"),
            || panic!("initialized NVML"),
        );
    }

    #[test]
    fn startup_skips_only_incomplete_ranges_and_warns_for_each_gpu_and_domain() {
        let json = r#"{"sets":{
            "0":{"minClock":800,"powerLimit":220000,"minMemClock":500,"maxMemClock":5000},
            "1":{"maxMemClock":5000,"targetTemp":75},
            "2":{"maxClock":1500,"minMemClock":800},
            "3":{"freqOffset":25}
        }}"#;
        let (config, warnings) =
            prepare_startup_profile(serde_json::from_str(json).unwrap(), false).unwrap();
        let expected: Config = serde_json::from_str(
            r#"{"sets":{
            "0":{"powerLimit":220000,"minMemClock":500,"maxMemClock":5000},
            "1":{"targetTemp":75},
            "3":{"freqOffset":25}
        }}"#,
        )
        .unwrap();
        assert_eq!(config.sets, expected.sets);
        assert_eq!(warnings.len(), 4);
        for (index, domain) in [(0, "core"), (1, "memory"), (2, "core"), (2, "memory")] {
            assert!(warnings
                .iter()
                .any(|w| w.contains(&format!("GPU {index}: skipping incomplete {domain}"))));
        }
        assert!(prepare_startup_profile(serde_json::from_str(json).unwrap(), true).is_err());
    }

    #[test]
    fn startup_rejects_empty_recovery_invalid_pairs_and_p0_conflicts() {
        for json in [
            r#"{"sets":{"0":{"minClock":800}}}"#,
            r#"{"sets":{"0":{"minClock":800,"minMemClock":900,"maxMemClock":400}}}"#,
            r#"{"sets":{"0":{"minClock":0,"maxClock":0},"1":{"powerLimit":220000}}}"#,
            r#"{"sets":{"0":{"p0Only":true,"freqOffset":100,"minClock":800}}}"#,
        ] {
            assert!(prepare_startup_profile(serde_json::from_str(json).unwrap(), false).is_err());
        }
    }

    #[test]
    fn elevated_apply_refuses_a_pipe_before_reading_it() {
        use std::{io::Read, os::fd::AsRawFd};
        let (mut reader, mut writer) = io::pipe().unwrap();
        std::io::Write::write_all(&mut writer, b"{}").unwrap();
        drop(writer);
        let path = format!("/proc/self/fd/{}", reader.as_raw_fd());
        let error = read_startup_profile(std::path::Path::new(&path), true)
            .err()
            .unwrap();
        assert!(error.contains("regular profile file"));
        let mut contents = String::new();
        reader.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "{}");
    }

    #[test]
    fn legacy_cli_cannot_launch_the_desktop_or_reset_clocks() {
        assert!(Cli::try_parse_from(["nvidia_oc", "gui"]).is_err());
        for flag in ["--reset-clock", "--reset-mem-clock"] {
            assert!(Cli::try_parse_from([
                "nvidia_oc",
                "set",
                "--index",
                "0",
                "--freq-offset",
                "10",
                flag
            ])
            .is_err());
        }
        for key in ["resetClock", "resetMemClock"] {
            let profile = serde_json::json!({"sets": {"0": {key: true}}});
            assert!(serde_json::from_value::<Config>(profile).is_err());
        }
    }

    #[test]
    fn p0_only_accepts_either_or_both_offsets() {
        for args in [
            &["--p0-only", "--freq-offset", "-100"][..],
            &["--p0-only", "--mem-offset", "0"],
            &["--p0-only", "--freq-offset", "120", "--mem-offset", "-50"],
        ] {
            let sets = parse_sets(args);
            assert!(sets.p0_only);
            assert!(sets.validate().is_ok());
        }
    }

    #[test]
    fn p0_only_rejects_missing_offsets_and_gpu_wide_settings() {
        assert!(Cli::try_parse_from(["nvidia_oc", "set", "--index", "0", "--p0-only"]).is_err());
        assert!(Sets {
            p0_only: true,
            ..Default::default()
        }
        .validate()
        .is_err());
        for args in [
            &["--power-limit", "200000"][..],
            &["--min-clock", "0", "--max-clock", "2000"],
            &["--min-mem-clock", "0", "--max-mem-clock", "5000"],
            &["--target-temp", "75"],
        ] {
            let sets = parse_sets(&[&["--p0-only", "--freq-offset", "100"], args].concat());
            assert!(sets.validate().is_err());
            assert!(parse_sets(args).validate().is_ok());
        }
    }

    #[test]
    fn misspelled_p0_flag_cannot_apply_global_offsets() {
        for key in ["p0_only", "p0only"] {
            let config = serde_json::json!({"sets": {"0": {"freqOffset": 100, key: true}}});
            assert!(serde_json::from_value::<Config>(config).is_err());
        }
        let misplaced = r#"{"p0Only":true,"sets":{"0":{"freqOffset":100}}}"#;
        assert!(serde_json::from_str::<Config>(misplaced).is_err());
    }

    #[test]
    fn p0_only_is_opt_in_per_gpu() {
        assert!(!parse_sets(&["--freq-offset", "100"]).p0_only);
        let config: Config = serde_json::from_str(
            r#"{"sets":{"0":{"freqOffset":100},"1":{"p0Only":true,"memOffset":-50}}}"#,
        )
        .unwrap();
        assert!(!config.sets[&0].p0_only);
        assert!(config.sets[&1].p0_only);
    }
}
