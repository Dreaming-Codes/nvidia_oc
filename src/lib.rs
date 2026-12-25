use clap::Args;
use nvml_wrapper::{error::NvmlError, Device};
use nvml_wrapper_sys::bindings::{
    nvmlReturn_enum_NVML_SUCCESS,
    nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_CURR,
    nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_MAX,
    nvmlTemperatureThresholds_enum_NVML_TEMPERATURE_THRESHOLD_ACOUSTIC_MIN, NvmlLib,
};
use serde::Deserialize;
use std::collections::HashMap;

mod cli;
mod p0;
pub use cli::run as run_cli;

#[cfg(feature = "gui")]
mod gui;
#[cfg(feature = "gui")]
mod writer;
#[cfg(feature = "gui")]
pub use gui::run as run_gui;
#[cfg(feature = "gui")]
pub use writer::run as run_writer;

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
    #[arg(skip)]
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
}

impl Sets {
    fn validate(&self) -> Result<(), &'static str> {
        for (min, max) in [
            (self.min_clock, self.max_clock),
            (self.min_mem_clock, self.max_mem_clock),
        ] {
            match (min, max) {
                (None, None) => (),
                (Some(low), Some(high)) if low <= high && high > 0 => (),
                (Some(_), Some(_)) => {
                    return Err("Clock limits must be ordered with a positive maximum.")
                }
                _ => return Err("Set both minimum and maximum clock limits."),
            }
        }
        if !self.p0_only {
            return Ok(());
        }
        if self.power_limit.is_some()
            || self.min_clock.is_some()
            || self.max_clock.is_some()
            || self.min_mem_clock.is_some()
            || self.max_mem_clock.is_some()
            || self.target_temp.is_some()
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

    #[test]
    fn settings_validation_requires_complete_and_ordered_clock_pairs() {
        for (min, max) in [("minClock", "maxClock"), ("minMemClock", "maxMemClock")] {
            for entry in [
                serde_json::json!({min: 800}),
                serde_json::json!({max: 2200}),
                serde_json::json!({min: 2200, max: 800}),
                serde_json::json!({min: 0, max: 0}),
            ] {
                let config: Config = serde_json::from_value(serde_json::json!({
                    "sets": {"0": {"freqOffset": 50}, "1": entry}
                }))
                .unwrap();
                assert!(config.sets[&1].validate().is_err());
            }
            for low in [0, 800, 2200] {
                let sets: Sets =
                    serde_json::from_value(serde_json::json!({min: low, max: 2200})).unwrap();
                assert!(sets.validate().is_ok());
            }
        }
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
}
