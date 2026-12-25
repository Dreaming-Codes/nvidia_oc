use crate::{ClockDomain, Sets, Setting, WriteReport};
use clap::{Args, Parser, Subcommand};
use nvml_wrapper::{Device, Nvml};
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
};

const PKEXEC_POLICY: &str = "/etc/nvidia_oc-pkexec.json";

fn authorize_pkexec(uid: &str, args: &[String], policy: impl io::Read) -> Result<(), &'static str> {
    let rules: HashMap<u32, Vec<Vec<String>>> =
        serde_json::from_reader(policy).map_err(|_| "Invalid /etc/nvidia_oc-pkexec.json.")?;
    let uid = uid.parse::<u32>().map_err(|_| "Invalid pkexec user ID.")?;
    if rules
        .get(&uid)
        .is_some_and(|requests| requests.iter().any(|request| request == args))
    {
        Ok(())
    } else {
        Err("This GPU request is not allowed by /etc/nvidia_oc-pkexec.json.")
    }
}

fn authorize() -> Result<(), &'static str> {
    if !rustix::process::geteuid().is_root() {
        return Err("Run the writer through an approved helper.");
    }
    let Some(uid) = std::env::var_os("PKEXEC_UID") else {
        return Ok(());
    };
    let policy = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(PKEXEC_POLICY)
        .map_err(|_| "Cannot open /etc/nvidia_oc-pkexec.json.")?;
    let metadata = policy
        .metadata()
        .map_err(|_| "Cannot check pkexec policy permissions.")?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err("Unsafe /etc/nvidia_oc-pkexec.json ownership or permissions.");
    }
    authorize_pkexec(
        uid.to_str().ok_or("Invalid pkexec user ID.")?,
        &std::env::args().skip(1).collect::<Vec<_>>(),
        policy,
    )
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub(crate) struct GpuTarget {
    #[arg(long, help = "NVML GPU index")]
    pub index: u32,
    #[arg(long, help = "Full GPU UUID expected at that index")]
    pub uuid: String,
}

impl GpuTarget {
    pub fn resolve<'a>(&self, nvml: &'a Nvml) -> Result<Device<'a>, &'static str> {
        let device = nvml
            .device_by_index(self.index)
            .map_err(|_| "GPU unavailable.")?;
        let uuid = device.uuid().map_err(|_| "Cannot verify the GPU UUID.")?;
        if uuid.is_empty() || uuid != self.uuid {
            return Err("GPU identity changed. Verify the index and UUID before retrying.");
        }
        Ok(device)
    }
}

#[derive(Parser, Debug)]
#[command(version, about = "Apply an authorized desktop request to a single GPU")]
pub(crate) struct Writer {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Subcommand, Debug)]
enum Operation {
    #[command(about = "Apply settings without clearing any clock locks")]
    Set {
        #[command(flatten)]
        target: GpuTarget,
        #[command(flatten)]
        sets: Sets,
    },
    #[command(about = "Clear current locks, including locks set by other applications")]
    Clear {
        #[command(flatten)]
        target: GpuTarget,
        #[command(flatten)]
        resets: Resets,
    },
    #[command(about = "Apply settings and clear current locks in other clock domains")]
    ApplyWithReset {
        #[command(flatten)]
        target: GpuTarget,
        #[command(flatten)]
        sets: Sets,
        #[command(flatten)]
        resets: Resets,
    },
}

#[derive(Args, Default, Debug, PartialEq, Eq)]
#[group(required = true, multiple = true)]
pub(crate) struct Resets {
    #[arg(long, help = "Clear the current core clock lock")]
    pub reset_clock: bool,
    #[arg(long, help = "Clear the current memory clock lock")]
    pub reset_mem_clock: bool,
}

impl Writer {
    pub(crate) fn request(self) -> Result<(GpuTarget, Sets, Resets), &'static str> {
        let (target, sets, resets) = match self.operation {
            Operation::Set { target, sets } => (target, sets, Resets::default()),
            Operation::Clear { target, resets } => (target, Sets::default(), resets),
            Operation::ApplyWithReset {
                target,
                sets,
                resets,
            } => (target, sets, resets),
        };
        sets.validate()?;
        if (resets.reset_clock && sets.min_clock.is_some())
            || (resets.reset_mem_clock && sets.min_mem_clock.is_some())
        {
            return Err("Cannot set and clear the same clock lock.");
        }
        Ok((target, sets, resets))
    }
}

fn report(event: WriteReport) {
    let mut out = io::stdout().lock();
    writeln!(out, "{}", serde_json::to_string(&event).unwrap())
        .and_then(|_| out.flush())
        .expect("Failed to report GPU setting");
}

pub fn run() {
    let (target, sets, resets) = Writer::parse().request().unwrap_or_else(|message| {
        clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            format!("{message}\n"),
        )
        .exit()
    });
    if let Err(message) = authorize() {
        eprintln!("Failed to authorize GPU changes. {message}");
        std::process::exit(1);
    }
    let nvml = Nvml::init().expect("Failed to initialize NVML");
    let mut device = target.resolve(&nvml).unwrap_or_else(|message| {
        eprintln!("Failed to select GPU {}. {message}", target.index);
        std::process::exit(1);
    });
    sets.apply(&mut device, report);
    if resets.reset_clock {
        Setting::Clock(ClockDomain::Core)
            .write(&mut report, || device.reset_gpu_locked_clocks())
            .expect("Failed to release GPU clocks");
    }
    if resets.reset_mem_clock {
        Setting::Clock(ClockDomain::Memory)
            .write(&mut report, || device.reset_mem_locked_clocks())
            .expect("Failed to release memory clocks");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkexec_requires_a_fresh_exact_match_for_each_user_and_request() {
        let rules = br#"{"1000":[["clear","--index","0","--uuid","GPU-A","--reset-clock"],["set","--index","0","--uuid","GPU-A","--power-limit","220000"]]}"#;
        let allowed = |uid, request: &str| {
            let args = request
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            authorize_pkexec(uid, &args, &rules[..]).is_ok()
        };
        assert!(allowed(
            "1000",
            "clear --index 0 --uuid GPU-A --reset-clock"
        ));
        assert!(!allowed(
            "1000",
            "clear --index 0 --uuid GPU-B --reset-clock"
        ));
        assert!(!allowed(
            "1001",
            "clear --index 0 --uuid GPU-A --reset-clock"
        ));
        assert!(!allowed(
            "1000",
            "clear --index 1 --uuid GPU-A --reset-clock"
        ));
        assert!(!allowed(
            "1000",
            "clear --index 0 --uuid GPU-A --reset-mem-clock"
        ));
        assert!(!allowed(
            "1000",
            "clear --index 0 --uuid GPU-A --reset-clock --reset-mem-clock"
        ));
        assert!(allowed(
            "1000",
            "set --index 0 --uuid GPU-A --power-limit 220000"
        ));
        assert!(!allowed(
            "1000",
            "set --index 0 --uuid GPU-A --power-limit 225000"
        ));
        assert!(!allowed(
            "1000",
            "apply-with-reset --index 0 --uuid GPU-A --power-limit 220000 --reset-clock"
        ));
    }

    #[test]
    fn writer_operations_have_separate_permissions() {
        for args in [
            "set --index 0 --power-limit 220000",
            "clear --index 0 --reset-clock",
            "apply-with-reset --index 0 --power-limit 220000 --reset-clock",
            "set --index 0 --uuid GPU-A --power-limit 220000 --reset-clock",
            "set --index 0 --uuid GPU-A --reset-mem-clock",
            "clear --index 0 --uuid GPU-A --reset-clock --freq-offset 20",
            "apply-with-reset --index 0 --uuid GPU-A --reset-clock",
            "apply-with-reset --index 0 --uuid GPU-A --power-limit 220000",
            "apply-with-reset --index 0 --uuid GPU-A --reset-clock --min-clock 900 --max-clock 2200",
            "apply-with-reset --index 0 --uuid GPU-A --reset-mem-clock --min-mem-clock 900 --max-mem-clock 2200",
            "set --index 0 --uuid GPU-A --freq-offset 100 --p0-only",
            "gui --demo",
            "--file profile.json",
        ] {
            let input = std::iter::once("nvidia_oc_apply").chain(args.split_whitespace());
            assert!(
                Writer::try_parse_from(input)
                    .ok()
                    .and_then(|w| w.request().ok())
                    .is_none(),
                "{args}"
            );
        }
    }
}
