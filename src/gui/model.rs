use crate::{get_acoustic_temperature, get_acoustic_temperature_range, Config, Sets};
use nvml_wrapper::{
    enum_wrappers::device::{Clock, PerformanceState, TemperatureSensor},
    Device, Nvml,
};
use std::{fs, path::Path, process::Command};

pub const CORE: usize = 0;
pub const MEMORY: usize = 1;
pub const POWER: usize = 2;
pub const TEMP: usize = 3;
pub const GPU_MIN: usize = 4;
pub const MEM_MIN: usize = 6;
pub const LABELS: [&str; 8] = [
    "Core offset",
    "Memory offset",
    "Power limit",
    "Target temperature",
    "Minimum core clock",
    "Maximum core clock",
    "Minimum memory clock",
    "Maximum memory clock",
];
const FLAGS: [&str; 8] = [
    "--freq-offset",
    "--mem-offset",
    "--power-limit",
    "--target-temp",
    "--min-clock",
    "--max-clock",
    "--min-mem-clock",
    "--max-mem-clock",
];

pub type Values = [Option<i64>; 8];
pub type Sample = [Option<u32>; 5];

fn values(s: Sets) -> Values {
    [
        s.freq_offset.map(Into::into),
        s.mem_offset.map(Into::into),
        s.power_limit.map(Into::into),
        s.target_temp.map(Into::into),
        s.min_clock.map(Into::into),
        s.max_clock.map(Into::into),
        s.min_mem_clock.map(Into::into),
        s.max_mem_clock.map(Into::into),
    ]
}

pub fn number(i: usize, n: i64) -> String {
    match i {
        POWER => (n as f64 / 1000.).to_string(),
        CORE | MEMORY if n > 0 => format!("+{n}"),
        _ => n.to_string(),
    }
}

pub fn unit(i: usize) -> &'static str {
    match i {
        POWER => "W",
        TEMP => "°C",
        _ => "MHz",
    }
}

pub fn display(i: usize, n: i64) -> String {
    format!("{} {}", number(i, n), unit(i))
}

pub struct Card {
    pub index: u32,
    pub name: String,
    pub current: Values,
    pub draft: Values,
    pub ranges: [(i64, i64); 8],
}

impl Card {
    pub fn read(index: u32, gpu: Device) -> Self {
        let offset = |clock, fallback| {
            gpu.clock_offset(clock, PerformanceState::Zero)
                .map(|o| (o.min_clock_offset_mhz as i64, o.max_clock_offset_mhz as i64))
                .ok()
                .filter(|(lo, hi)| lo < hi)
                .unwrap_or(fallback)
        };
        let power = gpu
            .power_management_limit_constraints()
            .ok()
            .map(|c| (c.min_limit as i64, c.max_limit as i64));
        let (lo, hi) = get_acoustic_temperature_range(&gpu);
        let temp = lo.zip(hi).map(|(a, b)| (a as i64, b as i64));
        let core_range = (
            0,
            gpu.max_clock_info(Clock::Graphics).unwrap_or(4000) as i64,
        );
        let mem_range = (0, gpu.max_clock_info(Clock::Memory).unwrap_or(16000) as i64);
        let current = values(Sets {
            freq_offset: gpu.gpc_clock_vf_offset().ok(),
            mem_offset: gpu.mem_clock_vf_offset().ok(),
            power_limit: gpu
                .power_management_limit()
                .or_else(|_| gpu.enforced_power_limit())
                .ok(),
            target_temp: get_acoustic_temperature(&gpu),
            ..Default::default()
        });
        Self {
            index,
            name: gpu.name().unwrap_or_else(|_| format!("GPU {index}")),
            current,
            draft: current,
            ranges: [
                offset(Clock::Graphics, (-500, 500)),
                offset(Clock::Memory, (-2000, 2000)),
                power.unwrap_or_default(),
                temp.unwrap_or_default(),
                core_range,
                core_range,
                mem_range,
                mem_range,
            ],
        }
    }

    pub fn editable(&self, i: usize) -> bool {
        self.draft[i].is_some() && self.ranges[i].0 < self.ranges[i].1
    }

    pub fn validate(&self, draft: Values) -> Result<(), String> {
        for i in [GPU_MIN, MEM_MIN] {
            match (draft[i], draft[i + 1]) {
                (Some(a), Some(b)) if a <= b && b > 0 => (),
                (None, None) => (),
                _ => {
                    return Err(format!(
                        "Check the {} clock range. Set both limits with a positive maximum.",
                        if i == GPU_MIN { "core" } else { "memory" }
                    ))
                }
            }
        }
        for (i, value) in draft.into_iter().enumerate() {
            if let Some(n) = value {
                if Some(n) == self.current[i] {
                    continue;
                }
                let (lo, hi) = self.ranges[i];
                if (i < GPU_MIN && self.current[i].is_none()) || lo >= hi {
                    return Err(format!("{} is unavailable on this GPU.", LABELS[i]));
                }
                if !(lo..=hi).contains(&n) {
                    return Err(format!(
                        "{} must be between {} and {}.",
                        LABELS[i],
                        display(i, lo),
                        display(i, hi)
                    ));
                }
            }
        }
        Ok(())
    }

    fn profile_entry(&self, data: &[u8]) -> Result<Option<Sets>, String> {
        let config: Config = serde_json::from_slice(data).map_err(|e| e.to_string())?;
        let entry = config.sets.get(&self.index).copied();
        if entry.is_some_and(|settings| settings.p0_only) {
            return Err(
                "Use the CLI for P0-only profiles. Desktop offsets apply to all states.".into(),
            );
        }
        Ok(entry)
    }

    pub fn load(&mut self, path: &Path) -> Result<(), String> {
        let data = fs::read(path).map_err(|e| e.to_string())?;
        let settings = self
            .profile_entry(&data)?
            .ok_or_else(|| format!("No settings for GPU {} in this file.", self.index))?;
        let mut next = self.current;
        let imported = values(settings);
        for i in [GPU_MIN, MEM_MIN] {
            if imported[i].is_some() != imported[i + 1].is_some() {
                return Err("The profile needs both minimum and maximum clock limits.".into());
            }
        }
        for (i, value) in imported.into_iter().enumerate() {
            if value.is_some() {
                next[i] = value;
            }
        }
        self.validate(next)?;
        self.draft = next;
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        self.validate(self.draft)?;
        let mut doc = match fs::read(path) {
            Ok(data) => {
                self.profile_entry(&data)?;
                serde_json::from_slice(&data).map_err(|e| e.to_string())?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({"sets":{}}),
            Err(e) => return Err(e.to_string()),
        };
        let v = self.draft;
        let sets = Sets {
            freq_offset: v[CORE].map(|n| n as i32),
            mem_offset: v[MEMORY].map(|n| n as i32),
            power_limit: v[POWER].map(|n| n as u32),
            target_temp: v[TEMP].map(|n| n as u32),
            min_clock: v[GPU_MIN].map(|n| n as u32),
            max_clock: v[GPU_MIN + 1].map(|n| n as u32),
            min_mem_clock: v[MEM_MIN].map(|n| n as u32),
            max_mem_clock: v[MEM_MIN + 1].map(|n| n as u32),
            ..Default::default()
        };
        let mut entry = serde_json::to_value(sets).map_err(|e| e.to_string())?;
        entry.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        doc["sets"][self.index.to_string()] = entry;
        let directory = path.parent().unwrap_or_else(|| Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(directory).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut file, &doc).map_err(|e| e.to_string())?;
        file.persist(path).map_err(|e| e.error.to_string())?;
        Ok(())
    }

    pub fn args(&self) -> Vec<String> {
        let mut args = vec!["set".into(), "--index".into(), self.index.to_string()];
        for (i, flag) in FLAGS.iter().take(GPU_MIN).enumerate() {
            if self.current[i] != self.draft[i] {
                if let Some(value) = self.draft[i] {
                    args.extend([flag.to_string(), value.to_string()]);
                }
            }
        }
        // NVML requires both endpoints even when only one changed.
        for (i, reset) in [(GPU_MIN, "--reset-clock"), (MEM_MIN, "--reset-mem-clock")] {
            if self.current[i..=i + 1] == self.draft[i..=i + 1] {
                continue;
            }
            if let (Some(a), Some(b)) = (self.draft[i], self.draft[i + 1]) {
                args.extend([
                    FLAGS[i].into(),
                    a.to_string(),
                    FLAGS[i + 1].into(),
                    b.to_string(),
                ]);
            } else {
                args.push(reset.into());
            }
        }
        args
    }
}

pub fn apply(args: Vec<String>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = if !sudo2::running_as_root() && which::which("pkexec").is_ok() {
        let mut cmd = Command::new("pkexec");
        cmd.arg(exe);
        cmd
    } else {
        Command::new(exe)
    };
    let result = cmd.args(args).output().map_err(|e| e.to_string())?;
    if result.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&result.stderr);
    Err(stderr
        .lines()
        .find(|line| line.starts_with("Failed"))
        .or_else(|| stderr.lines().find(|l| !l.is_empty()))
        .unwrap_or("Authorization cancelled.")
        .to_string())
}

pub fn sample(nvml: &Nvml, index: u32) -> Sample {
    let Ok(gpu) = nvml.device_by_index(index) else {
        return [None; 5];
    };
    [
        gpu.temperature(TemperatureSensor::Gpu).ok(),
        gpu.clock_info(Clock::Graphics).ok(),
        gpu.clock_info(Clock::Memory).ok(),
        gpu.power_usage().ok().map(|n| n / 1000),
        gpu.utilization_rates().ok().map(|u| u.gpu),
    ]
}

pub fn demo_card(index: u32) -> Card {
    let first = index == 0;
    let core = (0, if first { 2850 } else { 2625 });
    let mem = (0, if first { 10500 } else { 9500 });
    let current = [
        Some(0),
        Some(0),
        Some(if first { 285000 } else { 200000 }),
        Some(83),
        None,
        None,
        None,
        None,
    ];
    Card {
        index,
        name: if first {
            "GeForce RTX 4070 Ti"
        } else {
            "GeForce RTX 3070"
        }
        .into(),
        current,
        draft: current,
        ranges: [
            (-500, 500),
            (-2000, 2000),
            if first {
                (150000, 366000)
            } else {
                (100000, 240000)
            },
            (65, 88),
            core,
            core,
            mem,
            mem,
        ],
    }
}

pub fn demo_sample(card: &Card, tick: u32) -> Sample {
    let v = card.current;
    let wave = |n: u32| {
        ((tick + n) as f32 * 0.41).sin() * 0.5
            + ((tick * 17 + n * 13) as f32).sin() * 0.23
            + ((tick + n) as f32 * 0.13).cos() * 0.27
    };
    let clock = |i: usize, base: f32, delta: f32| (base + delta) as i64 + v[i].unwrap_or(0);
    let factor = if card.index == 0 { 1. } else { 0.76 };
    let mut core = clock(CORE, 2480. * factor, wave(2) * 135.);
    let mut mem = clock(MEMORY, 9800. * factor, wave(16) * 200.);
    for (n, i) in [(&mut core, GPU_MIN), (&mut mem, MEM_MIN)] {
        if let (Some(a), Some(b)) = (v[i], v[i + 1]) {
            *n = (*n).clamp(a, b);
        }
    }
    [
        Some((62. * factor + wave(5) * 3.) as u32),
        Some(core as u32),
        Some(mem as u32),
        Some(((v[POWER].unwrap() / 1000) as f32 * (0.65 + wave(7) * 0.14)) as u32),
        Some((68. + wave(7) * 20.) as u32),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Commands};
    use clap::Parser;

    fn parsed(card: &Card) -> Sets {
        let args = std::iter::once("nvidia_oc".to_owned()).chain(card.args());
        let Some(Commands::Set { index, sets }) = Cli::try_parse_from(args).unwrap().command else {
            panic!()
        };
        assert_eq!(index, card.index);
        sets
    }

    #[test]
    fn only_edits_are_sent_and_clocks_are_always_paired() {
        let mut card = demo_card(1);
        card.draft[CORE] = Some(-55);
        card.draft[POWER] = Some(180500);
        card.draft[GPU_MIN..=GPU_MIN + 1].copy_from_slice(&[Some(800), Some(2050)]);
        card.draft[MEM_MIN..=MEM_MIN + 1].copy_from_slice(&[Some(4000), Some(9000)]);
        assert_eq!(
            parsed(&card),
            Sets {
                freq_offset: Some(-55),
                power_limit: Some(180500),
                min_clock: Some(800),
                max_clock: Some(2050),
                min_mem_clock: Some(4000),
                max_mem_clock: Some(9000),
                ..Default::default()
            }
        );
        assert_eq!(display(POWER, 180500), "180.5 W");
        card.current = card.draft;
        card.draft[GPU_MIN] = Some(815);
        assert_eq!(
            parsed(&card),
            Sets {
                min_clock: Some(815),
                max_clock: Some(2050),
                ..Default::default()
            }
        );
        card.draft[GPU_MIN..].fill(None);
        assert_eq!(
            parsed(&card),
            Sets {
                reset_clock: true,
                reset_mem_clock: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn save_and_load_preserve_all_settings_and_other_gpus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let mut card = demo_card(0);
        card.draft = [
            Some(-120),
            Some(225),
            Some(250125),
            Some(77),
            Some(550),
            Some(2300),
            Some(1200),
            Some(9600),
        ];
        card.save(&path).unwrap();
        demo_card(1).save(&path).unwrap();
        let mut other = demo_card(0);
        other.load(&path).unwrap();
        assert_eq!(card.draft, other.draft);
        assert_ne!(other.draft, other.current);
    }

    #[test]
    fn desktop_never_converts_p0_only_offsets_to_global_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let profile = r#"{"sets":{"0":{"p0Only":true,"freqOffset":100}}}"#;
        fs::write(&path, profile).unwrap();
        let mut card = demo_card(0);
        assert!(card.load(&path).unwrap_err().contains("P0-only"));
        assert_eq!(card.current, card.draft);
        assert!(card.save(&path).unwrap_err().contains("P0-only"));
        assert_eq!(fs::read_to_string(&path).unwrap(), profile);
        demo_card(1).save(&path).unwrap();
        let config: Config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(config.sets[&0].p0_only);
        assert_eq!(config.sets[&0].freq_offset, Some(100));
    }

    #[test]
    fn reject_invalid_profiles_without_modifying_draft() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let mut card = demo_card(0);
        card.draft[CORE] = Some(35);
        let before = card.draft;
        for data in [
            r#"{"sets":{"1":{"freqOffset":10}}}"#,
            r#"{"sets":{"0":{"minClock":400}}}"#,
            r#"{"sets":{"0":{"minMemClock":8500,"maxMemClock":400}}}"#,
            r#"{"sets":{"0":{"powerLimit":500}}}"#,
            r#"{"sets":{"0":{"targetTemp":100}}}"#,
        ] {
            fs::write(&path, data).unwrap();
            assert!(card.load(&path).is_err());
            assert_eq!(card.draft, before);
        }
    }
}
