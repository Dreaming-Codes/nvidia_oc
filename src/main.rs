#[cfg(feature = "gui")]
mod gui;

use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::{generate, Generator, Shell};
use nvml_wrapper::{error::NvmlError, Device, Nvml};
use nvml_wrapper_sys::bindings::{
    nvmlReturn_enum_NVML_SUCCESS,
    nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_CURR,
    nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_MAX,
    nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_MIN, NvmlLib,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    io::{self, Write},
};

mod p0;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    /// Path to the config file
    #[arg(
        short,
        long,
        help = "Config file (default /etc/nvidia_oc.json for startup)"
    )]
    file: Option<std::path::PathBuf>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Open the desktop GPU tuner
    #[cfg(feature = "gui")]
    #[command(
        after_help = "Run the GUI as a regular user. By default it prefers pkexec when available.\n\
                      For terminal authorization, start it with 'gui --auth sudo' or 'gui --auth doas'.\n\
                      A denied request is never retried with another helper. For direct CLI use,\n\
                      run 'doas nvidia_oc set ...' or 'doas ./target/debug/nvidia_oc set ...'."
    )]
    Gui {
        /// Use simulated GPUs without accessing hardware
        #[arg(long)]
        demo: bool,

        #[arg(
            long,
            value_enum,
            conflicts_with = "demo",
            help = "Choose the authorization helper for Apply and Clear lock"
        )]
        auth: Option<AuthHelper>,
    },
    /// Sets GPU parameters like frequency offset and power limit
    Set {
        /// GPU index
        #[arg(short, long)]
        index: u32,

        #[arg(long, hide = true)]
        report_writes: bool,

        #[command(flatten)]
        sets: Sets,
    },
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

#[cfg(feature = "gui")]
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum AuthHelper {
    Pkexec,
    Sudo,
    Doas,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
enum ClockDomain {
    Core,
    Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
enum Scalar {
    CoreOffset,
    MemoryOffset,
    PowerLimit,
    TargetTemperature,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize)]
enum Setting {
    Scalar(Scalar),
    Clock(ClockDomain),
}

#[derive(Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
enum WriteReport {
    Started(Setting),
    Applied(Setting),
    Rejected(Setting),
}

impl Setting {
    fn write<E>(
        self,
        report: &mut impl FnMut(WriteReport),
        change: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        report(WriteReport::Started(self));
        let result = change();
        report(if result.is_ok() {
            WriteReport::Applied(self)
        } else {
            WriteReport::Rejected(self)
        });
        result
    }
}

#[derive(Args, Debug, Deserialize, serde::Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[group(required = true, multiple = true)]
struct Sets {
    /// GPU frequency offset
    #[arg(short, long, allow_hyphen_values = true)]
    freq_offset: Option<i32>,
    /// GPU memory frequency offset
    #[arg(long, allow_hyphen_values = true)]
    mem_offset: Option<i32>,
    /// Request core and memory offsets only in P-state 0 and verify driver readback.
    /// Cannot be combined with GPU-wide settings.
    #[arg(long)]
    #[serde(default)]
    p0_only: bool,
    /// GPU power limit in milliwatts
    #[arg(short, long)]
    power_limit: Option<u32>,
    /// GPU min clock
    #[arg(long, requires = "max_clock")]
    min_clock: Option<u32>,
    /// GPU max clock
    #[arg(long, requires = "min_clock")]
    max_clock: Option<u32>,
    /// GPU min memory clock
    #[arg(long, requires = "max_mem_clock")]
    min_mem_clock: Option<u32>,
    /// GPU max memory clock
    #[arg(long, requires = "min_mem_clock")]
    max_mem_clock: Option<u32>,
    /// Target temperature in Celsius (acoustic limit). The GPU will automatically
    /// adjust fan curves to maintain this temperature. Similar to MSI Afterburner's
    /// "target temperature" feature.
    #[arg(short, long)]
    target_temp: Option<u32>,
    /// Clear the current GPU clock lock, including one set by another application
    #[arg(long, conflicts_with = "min_clock")]
    #[serde(skip)]
    reset_clock: bool,
    /// Clear the current memory clock lock, including one set by another application
    #[arg(long, conflicts_with = "min_mem_clock")]
    #[serde(skip)]
    reset_mem_clock: bool,
}

impl Sets {
    fn validate(&self) -> Result<(), &'static str> {
        if !self.p0_only {
            return Ok(());
        }
        if self.power_limit.is_some()
            || self.min_clock.is_some()
            || self.max_clock.is_some()
            || self.min_mem_clock.is_some()
            || self.max_mem_clock.is_some()
            || self.target_temp.is_some()
            || self.reset_clock
            || self.reset_mem_clock
        {
            return Err(
                "Power limits, clock locks and target temperature apply to all P-states. \
                 Set them separately from P0 offsets.",
            );
        }
        if self.freq_offset.is_none() && self.mem_offset.is_none() {
            return Err("Specify a core or memory offset.");
        }
        Ok(())
    }

    fn apply(&self, device: &mut Device, mut report: impl FnMut(WriteReport)) {
        if self.p0_only {
            p0::apply(device, self.freq_offset, self.mem_offset)
                .unwrap_or_else(|error| panic!("Failed to apply P0 offsets: {error}"));
            return;
        }

        if let Some(freq_offset) = self.freq_offset {
            Setting::Scalar(Scalar::CoreOffset)
                .write(&mut report, || device.set_gpc_clock_vf_offset(freq_offset))
                .expect("Failed to set GPU frequency offset");
        }

        if let Some(mem_offset) = self.mem_offset {
            Setting::Scalar(Scalar::MemoryOffset)
                .write(&mut report, || device.set_mem_clock_vf_offset(mem_offset))
                .expect("Failed to set GPU memory frequency offset");
        }

        if let Some(limit) = self.power_limit {
            if let Err(e) = Setting::Scalar(Scalar::PowerLimit)
                .write(&mut report, || device.set_power_management_limit(limit))
            {
                match e {
                    NvmlError::InvalidArg => {
                        let mut error_msg = format!(
                            "Failed to set GPU power limit: {} mW is out of range.",
                            limit
                        );
                        if let Ok(constraints) = device.power_management_limit_constraints() {
                            error_msg.push_str(&format!(
                                " Valid range: {}-{} mW ({}-{} W)",
                                constraints.min_limit,
                                constraints.max_limit,
                                constraints.min_limit / 1000,
                                constraints.max_limit / 1000
                            ));
                        }
                        panic!("{}", error_msg);
                    }
                    _ => panic!("Failed to set GPU power limit: {:?}", e),
                }
            }
        }

        if let (Some(min_clock), Some(max_clock)) = (self.min_clock, self.max_clock) {
            Setting::Clock(ClockDomain::Core)
                .write(&mut report, || {
                    device.set_gpu_locked_clocks(
                        nvml_wrapper::enums::device::GpuLockedClocksSetting::Numeric {
                            min_clock_mhz: min_clock,
                            max_clock_mhz: max_clock,
                        },
                    )
                })
                .expect("Failed to set GPU min and max clocks");
        }

        if let (Some(min_mem_clock), Some(max_mem_clock)) = (self.min_mem_clock, self.max_mem_clock)
        {
            Setting::Clock(ClockDomain::Memory)
                .write(&mut report, || {
                    device.set_mem_locked_clocks(min_mem_clock, max_mem_clock)
                })
                .expect("Failed to set GPU min and max memory clocks");
        }

        if self.reset_clock {
            Setting::Clock(ClockDomain::Core)
                .write(&mut report, || device.reset_gpu_locked_clocks())
                .expect("Failed to release GPU clocks");
        }
        if self.reset_mem_clock {
            Setting::Clock(ClockDomain::Memory)
                .write(&mut report, || device.reset_mem_locked_clocks())
                .expect("Failed to release memory clocks");
        }
        if let Some(target_temp) = self.target_temp {
            if let Err(e) = Setting::Scalar(Scalar::TargetTemperature).write(&mut report, || {
                set_acoustic_temperature(device, target_temp)
            }) {
                let (min, max) = get_acoustic_temperature_range(device);
                let mut error_msg = format!(
                    "Failed to set target temperature: {}°C - {}",
                    target_temp, e
                );
                if let (Some(min), Some(max)) = (min, max) {
                    error_msg.push_str(&format!(" Valid range: {}°C - {}°C", min, max));
                }
                panic!("{}", error_msg);
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    sets: HashMap<u32, Sets>,
}

fn main() {
    let cli = Cli::parse();

    match &cli.command {
        #[cfg(feature = "gui")]
        Some(Commands::Gui { demo, auth }) => gui::run(*demo, cli.file, *auth),
        Some(Commands::Set {
            index,
            sets,
            report_writes,
        }) => {
            if let Err(message) = sets.validate() {
                clap::Error::raw(
                    clap::error::ErrorKind::ArgumentConflict,
                    format!("--p0-only: {message}\n"),
                )
                .exit();
            }
            escalate_permissions().expect("Failed to escalate permissions");

            sudo2::escalate_if_needed()
                .or_else(|_| sudo2::doas())
                .or_else(|_| sudo2::pkexec())
                .expect("Failed to escalate privileges");

            let nvml = Nvml::init().expect("Failed to initialize NVML");

            let mut device = nvml.device_by_index(*index).expect("Failed to get GPU");

            sets.apply(&mut device, |report| {
                if *report_writes {
                    let mut out = io::stdout().lock();
                    writeln!(out, "{}", serde_json::to_string(&report).unwrap())
                        .and_then(|_| out.flush())
                        .expect("Failed to report GPU setting");
                }
            });
            if !report_writes {
                println!("Successfully set GPU parameters.");
            }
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
        None => {
            let Ok(config_file) =
                std::fs::read_to_string(cli.file.unwrap_or_else(|| "/etc/nvidia_oc.json".into()))
            else {
                panic!("Configuration file not found and no valid arguments were provided. Run `nvidia_oc --help` for more information.");
            };

            let config: Config =
                serde_json::from_str(&config_file).expect("Invalid configuration file");
            for (index, sets) in &config.sets {
                if let Err(message) = sets.validate() {
                    panic!("Invalid configuration for GPU {index}: {message}");
                }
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

/// Sets the acoustic (target) temperature threshold.
/// The GPU will automatically adjust fan curves to maintain this temperature.
fn set_acoustic_temperature(device: &Device, temp_celsius: u32) -> Result<(), String> {
    let handle = unsafe { device.handle() };
    let mut temp = temp_celsius as i32;

    // Load the NVML library
    let nvml_lib = unsafe {
        NvmlLib::new("libnvidia-ml.so.1")
            .or_else(|_| NvmlLib::new("libnvidia-ml.so"))
            .map_err(|e| format!("Failed to load NVML library: {:?}", e))?
    };

    let set = nvml_lib
        .nvmlDeviceSetTemperatureThreshold
        .as_ref()
        .map_err(|e| e.to_string())?;
    let result = unsafe {
        set(
            handle,
            nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_CURR,
            &mut temp,
        )
    };

    if result == nvmlReturn_enum_NVML_SUCCESS {
        Ok(())
    } else {
        Err(format!("NVML error code: {}", result))
    }
}

/// Gets the current acoustic (target) temperature threshold.
fn get_acoustic_temperature(device: &Device) -> Option<u32> {
    let handle = unsafe { device.handle() };
    let mut temp: u32 = 0;

    let nvml_lib = unsafe {
        NvmlLib::new("libnvidia-ml.so.1")
            .or_else(|_| NvmlLib::new("libnvidia-ml.so"))
            .ok()?
    };

    let get = nvml_lib.nvmlDeviceGetTemperatureThreshold.as_ref().ok()?;
    let result = unsafe {
        get(
            handle,
            nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_CURR,
            &mut temp,
        )
    };

    if result == nvmlReturn_enum_NVML_SUCCESS {
        Some(temp)
    } else {
        None
    }
}

/// Gets the min and max acoustic temperature range.
fn get_acoustic_temperature_range(device: &Device) -> (Option<u32>, Option<u32>) {
    let handle = unsafe { device.handle() };
    let mut min_temp: u32 = 0;
    let mut max_temp: u32 = 0;

    let nvml_lib = match unsafe {
        NvmlLib::new("libnvidia-ml.so.1").or_else(|_| NvmlLib::new("libnvidia-ml.so"))
    } {
        Ok(lib) => lib,
        Err(_) => return (None, None),
    };

    let Ok(get) = nvml_lib.nvmlDeviceGetTemperatureThreshold.as_ref() else {
        return (None, None);
    };
    let min_result = unsafe {
        get(
            handle,
            nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_MIN,
            &mut min_temp,
        )
    };

    let max_result = unsafe {
        get(
            handle,
            nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_MAX,
            &mut max_temp,
        )
    };

    let min = if min_result == nvmlReturn_enum_NVML_SUCCESS {
        Some(min_temp)
    } else {
        None
    };

    let max = if max_result == nvmlReturn_enum_NVML_SUCCESS {
        Some(max_temp)
    } else {
        None
    };

    (min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_sets(args: &[&str]) -> Sets {
        let cli =
            Cli::try_parse_from(["nvidia_oc", "set", "--index", "0"].iter().chain(args)).unwrap();
        let Some(Commands::Set { sets, .. }) = cli.command else {
            unreachable!()
        };
        sets
    }

    #[test]
    fn write_reports_bracket_each_driver_call() {
        use std::cell::RefCell;
        for setting in [
            Setting::Clock(ClockDomain::Core),
            Setting::Clock(ClockDomain::Memory),
            Setting::Scalar(Scalar::CoreOffset),
            Setting::Scalar(Scalar::MemoryOffset),
            Setting::Scalar(Scalar::PowerLimit),
            Setting::Scalar(Scalar::TargetTemperature),
        ] {
            for success in [true, false] {
                let reports = RefCell::new(Vec::new());
                let result = setting.write(&mut |event| reports.borrow_mut().push(event), || {
                    assert_eq!(*reports.borrow(), [WriteReport::Started(setting)]);
                    if success {
                        Ok(())
                    } else {
                        Err(NvmlError::InvalidArg)
                    }
                });
                assert_eq!(result.is_ok(), success);
                let expected = if success {
                    WriteReport::Applied(setting)
                } else {
                    WriteReport::Rejected(setting)
                };
                assert_eq!(
                    reports.into_inner(),
                    [WriteReport::Started(setting), expected]
                );
            }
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
        assert!(parse_sets(&["--p0-only"]).validate().is_err());
        for args in [
            &["--power-limit", "200000"][..],
            &["--min-clock", "0", "--max-clock", "2000"],
            &["--min-mem-clock", "0", "--max-mem-clock", "5000"],
            &["--target-temp", "75"],
            &["--reset-clock"],
            &["--reset-mem-clock"],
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
