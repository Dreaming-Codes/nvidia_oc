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
    let cli = Cli::parse();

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
            escalate_permissions().expect("Failed to escalate permissions");

            sudo2::escalate_if_needed()
                .or_else(|_| sudo2::doas())
                .or_else(|_| sudo2::pkexec())
                .expect("Failed to escalate privileges");

            let nvml = Nvml::init().expect("Failed to initialize NVML");

            let mut device = nvml.device_by_index(args.index).expect("Failed to get GPU");

            sets.apply(&mut device, |_| {});
            println!("Successfully set GPU parameters.");
        }
        Some(Commands::Get { index }) => {
            let nvml = Nvml::init().expect("Failed to initialize NVML");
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
            let config = read_startup_profile(&path).unwrap_or_else(|message| {
                eprintln!("Cannot use {}. {message}", path.display());
                std::process::exit(1);
            });
            if matches!(cli.command, Some(Commands::Check)) {
                println!(
                    "Startup profile passed offline validation. Hardware limits were not checked."
                );
                return;
            }

            escalate_permissions().expect("Failed to escalate permissions");
            let nvml = Nvml::init().expect("Failed to initialize NVML");

            for (index, sets) in config.sets {
                let mut device = nvml.device_by_index(index).expect("Failed to get GPU");
                sets.apply(&mut device, |_| {});
            }
            println!("Successfully set GPU parameters.");
        }
        Some(Commands::Completion { shell }) => {
            generate_completion_script(*shell);
        }
    }
}

fn read_startup_profile(path: &std::path::Path) -> Result<Config, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let config: Config = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    let mut invalid = Vec::new();
    for (&index, settings) in &config.sets {
        if let Err(message) = settings.validate() {
            invalid.push((index, message));
        }
    }
    if invalid.is_empty() {
        return Ok(config);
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
