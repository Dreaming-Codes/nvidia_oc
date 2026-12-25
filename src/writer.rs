use crate::{ClockDomain, Sets, Setting, WriteReport};
use clap::{Args, Parser, Subcommand};
use nvml_wrapper::Nvml;
use std::io::{self, Write};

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
        #[arg(long)]
        index: u32,
        #[command(flatten)]
        sets: Sets,
    },
    #[command(about = "Clear current locks, including locks set by other applications")]
    Clear {
        #[arg(long)]
        index: u32,
        #[command(flatten)]
        resets: Resets,
    },
    #[command(about = "Apply settings and clear current locks in other clock domains")]
    ApplyWithReset {
        #[arg(long)]
        index: u32,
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
    pub(crate) fn request(self) -> Result<(u32, Sets, Resets), &'static str> {
        let (index, sets, resets) = match self.operation {
            Operation::Set { index, sets } => (index, sets, Resets::default()),
            Operation::Clear { index, resets } => (index, Sets::default(), resets),
            Operation::ApplyWithReset {
                index,
                sets,
                resets,
            } => (index, sets, resets),
        };
        if (resets.reset_clock && sets.min_clock.is_some())
            || (resets.reset_mem_clock && sets.min_mem_clock.is_some())
        {
            return Err("Cannot set and clear the same clock lock.");
        }
        Ok((index, sets, resets))
    }
}

fn report(event: WriteReport) {
    let mut out = io::stdout().lock();
    writeln!(out, "{}", serde_json::to_string(&event).unwrap())
        .and_then(|_| out.flush())
        .expect("Failed to report GPU setting");
}

pub fn run() {
    let (index, sets, resets) = Writer::parse().request().unwrap_or_else(|message| {
        clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            format!("{message}\n"),
        )
        .exit()
    });
    if !rustix::process::geteuid().is_root() {
        eprintln!("Failed to authorize GPU changes. Run the writer through an approved helper.");
        std::process::exit(1);
    }
    let nvml = Nvml::init().expect("Failed to initialize NVML");
    let mut device = nvml.device_by_index(index).expect("Failed to get GPU");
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
    fn writer_operations_have_separate_permissions() {
        for args in [
            "set --index 0 --power-limit 220000 --reset-clock",
            "set --index 0 --reset-mem-clock",
            "clear --index 0 --reset-clock --freq-offset 20",
            "apply-with-reset --index 0 --reset-clock",
            "apply-with-reset --index 0 --power-limit 220000",
            "apply-with-reset --index 0 --reset-clock --min-clock 900 --max-clock 2200",
            "apply-with-reset --index 0 --reset-mem-clock --min-mem-clock 900 --max-mem-clock 2200",
            "set --index 0 --freq-offset 100 --p0-only",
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
