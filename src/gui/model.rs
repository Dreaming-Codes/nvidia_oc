use crate::writer::GpuTarget;
use crate::{
    get_acoustic_temperature, get_acoustic_temperature_range, AuthHelper, ClockDomain, Config,
    Scalar, Sets, Setting, WriteReport,
};
use nvml_wrapper::{
    enum_wrappers::device::{Clock, PerformanceState, TemperatureSensor},
    Device, Nvml,
};
use rustix::process::{kill_process, pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};
use std::{
    collections::HashSet,
    fs,
    io::{self, Read},
    os::{
        fd::OwnedFd,
        unix::fs::{fchown, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

pub const CORE: usize = Scalar::CoreOffset as usize;
pub const MEMORY: usize = Scalar::MemoryOffset as usize;
pub const POWER: usize = Scalar::PowerLimit as usize;
pub const TEMP: usize = Scalar::TargetTemperature as usize;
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

#[derive(Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    KeptExistingValues,
    SkippedSnapshots,
}

impl ClockDomain {
    fn range(self) -> std::ops::Range<usize> {
        match self {
            Self::Core => GPU_MIN..GPU_MIN + 2,
            Self::Memory => MEM_MIN..MEM_MIN + 2,
        }
    }

    fn reset_flag(self) -> &'static str {
        match self {
            Self::Core => "--reset-clock",
            Self::Memory => "--reset-mem-clock",
        }
    }
}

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

pub fn read_values(gpu: &Device) -> Values {
    values(Sets {
        freq_offset: gpu.gpc_clock_vf_offset().ok(),
        mem_offset: gpu.mem_clock_vf_offset().ok(),
        power_limit: gpu.power_management_limit().ok(),
        target_temp: get_acoustic_temperature(gpu),
        ..Default::default()
    })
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

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DemoProfile {
    demo: Config,
}

struct Batch {
    draft: Values,
    requested: HashSet<Setting>,
}

pub struct Card {
    failed_batch: Option<Batch>,
    edited: [bool; 8],
    unverified: [bool; GPU_MIN],
    demo: bool,
    pub target: GpuTarget,
    pub name: String,
    pub current: Values,
    pub draft: Values,
    pub unconfirmed: HashSet<ClockDomain>,
    pub ranges: [(i64, i64); 8],
}

impl Card {
    pub fn read(index: u32, gpu: Device) -> Option<Self> {
        let uuid = gpu.uuid().ok().filter(|id| !id.is_empty())?;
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
        let current = read_values(&gpu);
        Some(Self {
            failed_batch: None,
            demo: false,
            target: GpuTarget { index, uuid },
            name: gpu.name().unwrap_or_else(|_| format!("GPU {index}")),
            current,
            draft: current,
            unconfirmed: HashSet::new(),
            edited: [false; 8],
            unverified: [false; GPU_MIN],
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
        })
    }

    pub fn unverified(&self, i: usize) -> bool {
        i < GPU_MIN && self.unverified[i]
    }

    pub fn changed(&self, i: usize) -> bool {
        self.current[i] != self.draft[i] || self.edited[i]
    }

    pub fn change_count(&self) -> usize {
        (0..self.draft.len()).filter(|&i| self.changed(i)).count()
    }

    pub fn edit(&mut self, i: usize, value: i64) {
        self.failed_batch = None;
        self.draft[i] = Some(value);
        self.edited[i] = true;
    }

    pub fn revert(&mut self) {
        self.failed_batch = None;
        self.reset_draft();
    }

    fn reset_draft(&mut self) {
        self.draft = self.current;
        self.edited.fill(false);
    }

    fn discard_completed_batch(&mut self) {
        if self.failed_batch.as_ref().is_some_and(|batch| {
            batch.requested.iter().all(|setting| match *setting {
                Setting::Scalar(field) => {
                    !self.changed(field as usize) && !self.unverified(field as usize)
                }
                Setting::Clock(domain) => {
                    !self.clock_changed(domain) && !self.unconfirmed.contains(&domain)
                }
            })
        }) {
            self.failed_batch = None;
        }
    }

    pub fn can_restage(&self) -> bool {
        self.failed_batch.is_some()
    }

    pub fn restage(&mut self) {
        let Some(batch) = self.failed_batch.take() else {
            return;
        };
        for setting in batch.requested {
            let range = match setting {
                Setting::Scalar(field) => field as usize..field as usize + 1,
                Setting::Clock(domain) => domain.range(),
            };
            for i in range {
                self.draft[i] = batch.draft[i];
                self.edited[i] = true;
            }
        }
    }

    pub fn editable(&self, i: usize) -> bool {
        self.draft[i].is_some() && self.ranges[i].0 < self.ranges[i].1
    }

    pub fn validate_draft(&self) -> Result<(), String> {
        let mut edits = self.draft;
        for (i, value) in edits.iter_mut().take(GPU_MIN).enumerate() {
            if !self.changed(i) {
                *value = None;
            }
        }
        self.validate(edits)
    }

    fn validate(&self, draft: Values) -> Result<(), String> {
        self.validate_clocks(draft)?;
        for (i, value) in draft.into_iter().take(GPU_MIN).enumerate() {
            if let Some(n) = value {
                self.validate_value(i, n)?;
            }
        }
        Ok(())
    }

    fn validate_clocks(&self, draft: Values) -> Result<(), String> {
        for i in [GPU_MIN, MEM_MIN] {
            match (draft[i], draft[i + 1]) {
                (Some(a), Some(b)) if a <= b && b > 0 => {
                    self.validate_value(i, a)?;
                    self.validate_value(i + 1, b)?;
                }
                (None, None) => (),
                _ => {
                    return Err(format!(
                        "Check the {} clock range. Set both limits with a positive maximum.",
                        if i == GPU_MIN { "core" } else { "memory" }
                    ))
                }
            }
        }
        Ok(())
    }

    fn validate_value(&self, i: usize, n: i64) -> Result<(), String> {
        let (lo, hi) = self.ranges[i];
        if (i < GPU_MIN && self.current[i].is_none()) || lo >= hi {
            return Err(format!("{} is unavailable on this GPU.", LABELS[i]));
        }
        if !(lo..=hi).contains(&n) {
            return Err(format!(
                "The app accepts {} from {} to {}.",
                LABELS[i].to_lowercase(),
                display(i, lo),
                display(i, hi)
            ));
        }
        Ok(())
    }

    fn profile_entry(&self, data: &[u8]) -> Result<Option<Sets>, String> {
        let config: Config = if self.demo {
            serde_json::from_slice::<DemoProfile>(data)
                .map_err(|_| "Demo mode requires a separate demo profile.".to_string())?
                .demo
        } else {
            serde_json::from_slice(data).map_err(|e| format!("Invalid live profile. {e}"))?
        };
        let entry = config.sets.get(&self.target.index).copied();
        if entry.is_some_and(|settings| settings.p0_only) {
            return Err(
                "Use the CLI for P0-only profiles. Desktop offsets apply to all states.".into(),
            );
        }
        Ok(entry)
    }

    pub fn load(&mut self, path: &Path) -> Result<(), String> {
        let mut data = Vec::new();
        open_profile(path)
            .and_then(|mut file| file.read_to_end(&mut data))
            .map_err(|e| e.to_string())?;
        let settings = self
            .profile_entry(&data)?
            .ok_or_else(|| format!("No settings for GPU {} in this file.", self.target.index))?;
        let imported = values(settings);
        self.validate(imported)?;
        self.revert();
        for (i, value) in imported.into_iter().enumerate() {
            if let Some(n) = value {
                self.edit(i, n);
            }
        }
        Ok(())
    }

    pub fn save(&self, requested: &Path) -> Result<SaveOutcome, String> {
        self.validate_draft()?;
        let path = profile_destination(requested)?;
        let directory = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = ProfileDirectoryLock::acquire(directory)?;
        let original = read_profile(&path)?;
        let mut v = self.draft;
        let mut skipped_snapshots = false;
        for (i, value) in v.iter_mut().take(GPU_MIN).enumerate() {
            if !self.changed(i)
                && (self.unverified(i) || value.is_some_and(|n| self.validate_value(i, n).is_err()))
            {
                *value = None;
                skipped_snapshots = true;
            }
        }
        let mut doc = match &original {
            Some((data, _)) => {
                if let Some(existing) = self.profile_entry(data)? {
                    for (field, saved) in v.iter_mut().zip(values(existing)) {
                        *field = field.or(saved);
                    }
                    self.validate_clocks(v)?;
                }
                serde_json::from_slice(data).map_err(|e| e.to_string())?
            }
            None => serde_json::json!({}),
        };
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
        let profile = if self.demo {
            &mut doc["demo"]
        } else {
            &mut doc
        };
        profile["sets"][self.target.index.to_string()] = entry;
        let mut file = tempfile::NamedTempFile::new_in(directory).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut file, &doc).map_err(|e| e.to_string())?;
        if let Some((_, access)) = &original {
            access
                .apply(file.as_file())
                .map_err(|e| format!("Cannot preserve profile permissions. {e}"))?;
        }
        file.as_file()
            .sync_all()
            .map_err(|e| format!("Cannot sync profile. {e}"))?;
        if profile_destination(requested)? != path || read_profile(&path)? != original {
            return Err("The profile changed during save. Reload it and try again.".into());
        }
        file.persist(path).map_err(|e| e.error.to_string())?;
        parent
            .0
            .sync_all()
            .map_err(|e| format!("Profile replaced, but directory sync failed. {e}"))?;
        Ok(if skipped_snapshots {
            SaveOutcome::SkippedSnapshots
        } else if v == self.draft {
            SaveOutcome::Saved
        } else {
            SaveOutcome::KeptExistingValues
        })
    }

    pub fn reset_domains(&self) -> Option<&'static str> {
        let clears = |i: usize| self.changed(i) && self.draft[i].is_none();
        match (clears(GPU_MIN), clears(MEM_MIN)) {
            (true, true) => Some("core and memory clock locks"),
            (true, false) => Some("core clock lock"),
            (false, true) => Some("memory clock lock"),
            (false, false) => None,
        }
    }

    pub fn toggle_clock(&mut self, domain: ClockDomain) {
        self.failed_batch = None;
        let i = domain.range().start;
        if self.draft[i].is_some() {
            self.draft[domain.range()].fill(None);
            self.edited[domain.range()].fill(false);
        } else {
            self.edit(i, self.current[i].unwrap_or(0));
            self.edit(i + 1, self.current[i + 1].unwrap_or(self.ranges[i].1));
        }
    }

    fn clock_changed(&self, domain: ClockDomain) -> bool {
        domain.range().any(|i| self.changed(i))
    }

    pub fn confirm_clear(&mut self, domain: ClockDomain) {
        if !self.clock_changed(domain) {
            self.draft[domain.range()].fill(None);
        }
        self.current[domain.range()].fill(None);
        self.unconfirmed.remove(&domain);
        self.discard_completed_batch();
    }

    pub fn submission(&self, clear_only: Option<ClockDomain>) -> (Submission, Vec<String>) {
        let mut args = vec![
            "set".into(),
            "--index".into(),
            self.target.index.to_string(),
            "--uuid".into(),
            self.target.uuid.clone(),
        ];
        let mut submission = Submission {
            target: self.target.clone(),
            requested: HashSet::new(),
            change: match clear_only {
                Some(domain) => Change::Clear(domain),
                None => Change::Apply(self.draft),
            },
        };
        if let Some(domain) = clear_only {
            args[0] = "clear".into();
            submission.requested.insert(Setting::Clock(domain));
            args.push(domain.reset_flag().into());
            return (submission, args);
        }
        for field in [
            Scalar::CoreOffset,
            Scalar::MemoryOffset,
            Scalar::PowerLimit,
            Scalar::TargetTemperature,
        ] {
            let i = field as usize;
            if self.changed(i) {
                if let Some(value) = self.draft[i] {
                    submission.requested.insert(Setting::Scalar(field));
                    args.extend([FLAGS[i].to_string(), value.to_string()]);
                }
            }
        }
        let mut resets = 0;
        // NVML requires both endpoints even when only one changed.
        for (i, domain) in [(GPU_MIN, ClockDomain::Core), (MEM_MIN, ClockDomain::Memory)] {
            if !self.clock_changed(domain) {
                continue;
            }
            submission.requested.insert(Setting::Clock(domain));
            if let (Some(a), Some(b)) = (self.draft[i], self.draft[i + 1]) {
                args.extend([
                    FLAGS[i].into(),
                    a.to_string(),
                    FLAGS[i + 1].into(),
                    b.to_string(),
                ]);
            } else {
                args.push(domain.reset_flag().into());
                resets += 1;
            }
        }
        if resets != 0 {
            args[0] = if resets == submission.requested.len() {
                "clear"
            } else {
                "apply-with-reset"
            }
            .into();
        }
        (submission, args)
    }
}

struct ProfileDirectoryLock(fs::File);

impl ProfileDirectoryLock {
    fn acquire(directory: &Path) -> Result<Self, String> {
        let file = fs::File::open(directory).map_err(|e| e.to_string())?;
        file.try_lock()
            .map_err(|e| format!("Cannot lock profile directory. Try saving again. {e}"))?;
        Ok(Self(file))
    }
}

impl Drop for ProfileDirectoryLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn profile_destination(path: &Path) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => fs::canonicalize(path).map_err(|e| format!("Cannot resolve profile. {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path.to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

const ACCESS_ACL: &str = "system.posix_acl_access";

fn read_attribute(file: &fs::File, name: &str) -> io::Result<Option<Vec<u8>>> {
    use rustix::io::Errno;
    let mut bytes = vec![0; 65536];
    match rustix::fs::fgetxattr(file, name, &mut bytes[..]) {
        Ok(len) => {
            bytes.truncate(len);
            Ok(Some(bytes))
        }
        Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[derive(PartialEq, Eq)]
struct ProfileAccess {
    uid: u32,
    gid: u32,
    mode: u32,
    acl: Option<Vec<u8>>,
    selinux: Option<Vec<u8>>,
}

impl ProfileAccess {
    fn read(file: &fs::File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if metadata.nlink() > 1 {
            return Err(io::Error::other(
                "Profile has multiple hard links. Save to a separate file.",
            ));
        }
        Ok(Self {
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode() & 0o7777,
            acl: read_attribute(file, ACCESS_ACL)?,
            selinux: read_attribute(file, "security.selinux")?,
        })
    }

    fn apply(&self, file: &fs::File) -> io::Result<()> {
        let initial = Self::read(file)?;
        if self.selinux != initial.selinux {
            return Err(io::Error::other(
                "SELinux label would change. Save to a separate file.",
            ));
        }
        if self.uid != initial.uid || self.gid != initial.gid {
            fchown(file, Some(self.uid), Some(self.gid))?;
        }
        if let Some(acl) = &self.acl {
            rustix::fs::fsetxattr(file, ACCESS_ACL, acl, rustix::fs::XattrFlags::empty())?;
        } else if initial.acl.is_some() {
            rustix::fs::fremovexattr(file, ACCESS_ACL)?;
        }
        file.set_permissions(fs::Permissions::from_mode(self.mode))?;
        if Self::read(file)? != *self {
            return Err(io::Error::other("File access would change."));
        }
        Ok(())
    }
}

fn open_profile(path: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Choose a regular file for the profile."));
    }
    Ok(file)
}

fn read_profile(path: &Path) -> Result<Option<(Vec<u8>, ProfileAccess)>, String> {
    let mut file = match open_profile(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let access = ProfileAccess::read(&file).map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(|e| e.to_string())?;
    Ok(Some((data, access)))
}

enum Change {
    Apply(Values),
    Clear(ClockDomain),
}

pub struct Submission {
    pub target: GpuTarget,
    change: Change,
    requested: HashSet<Setting>,
}

#[derive(Clone, Debug)]
pub struct HelperOutput {
    status: Result<ExitStatus, String>,
    stdout: Vec<u8>,
    stdout_complete: bool,
    stderr: Vec<u8>,
}

impl Submission {
    pub fn finish(
        self,
        cards: &mut [Card],
        result: Result<HelperOutput, String>,
        readback: Option<Values>,
    ) -> Result<String, String> {
        let output = result?;
        let card = cards
            .iter_mut()
            .find(|c| c.target == self.target)
            .ok_or_else(|| format!("GPU {} is no longer available.", self.target.index))?;
        let success = output.status.as_ref().is_ok_and(ExitStatus::success);
        let same_draft = matches!(self.change, Change::Apply(draft) if card.draft == draft);
        let mut pending = if output.stdout_complete {
            HashSet::new()
        } else {
            self.requested.clone()
        };
        let mut cleared = false;
        for line in output.stdout.split(|byte| *byte == b'\n') {
            match serde_json::from_slice::<WriteReport>(line) {
                Ok(WriteReport::Started(setting)) => {
                    pending.insert(setting);
                }
                Ok(WriteReport::Applied(setting)) => {
                    pending.remove(&setting);
                    match (&self.change, setting) {
                        (Change::Clear(target), Setting::Clock(domain)) if *target == domain => {
                            card.confirm_clear(domain);
                            cleared = true;
                        }
                        (Change::Clear(_), _) => (),
                        (Change::Apply(draft), Setting::Clock(domain)) => {
                            card.unconfirmed.remove(&domain);
                            card.current[domain.range()].copy_from_slice(&draft[domain.range()]);
                            if card.draft[domain.range()] == draft[domain.range()] {
                                card.edited[domain.range()].fill(false);
                            }
                        }
                        (Change::Apply(draft), Setting::Scalar(field)) => {
                            let i = field as usize;
                            card.current[i] = draft[i];
                            card.unverified[i] = false;
                            if card.draft[i] == draft[i] {
                                card.edited[i] = false;
                            }
                        }
                    }
                }
                Ok(WriteReport::Rejected(setting)) => {
                    pending.remove(&setting);
                }
                Err(_) => (),
            }
        }
        if let Change::Apply(draft) = self.change {
            if success {
                card.current = draft;
            }
            if let Some(readback) = readback {
                for (i, measured) in readback.into_iter().take(GPU_MIN).enumerate() {
                    if measured.is_some() {
                        if !card.changed(i) {
                            card.draft[i] = measured;
                        }
                        card.current[i] = measured;
                        card.unverified[i] = false;
                    }
                }
                pending.retain(|setting| match setting {
                    Setting::Scalar(field) => readback[*field as usize].is_none(),
                    Setting::Clock(_) => true,
                });
            }
            if success && pending.is_empty() && same_draft {
                card.reset_draft();
            }
        }
        let unconfirmed = !pending.is_empty();
        for setting in pending {
            match setting {
                Setting::Clock(domain) => {
                    if !card.clock_changed(domain) {
                        card.draft[domain.range()].fill(None);
                    }
                    if card.draft[domain.range().start].is_none() {
                        card.edited[domain.range()].fill(false);
                    }
                    card.unconfirmed.insert(domain);
                    card.current[domain.range()].fill(None);
                }
                Setting::Scalar(field) => card.unverified[field as usize] = true,
            }
        }
        if let Change::Apply(draft) = self.change {
            let reduced = self.requested.iter().any(|setting| match setting {
                Setting::Scalar(field) => !card.changed(*field as usize),
                Setting::Clock(domain) => !card.clock_changed(*domain),
            });
            if same_draft
                && self.requested.len() > 1
                && reduced
                && (unconfirmed || (!success && card.change_count() > 0))
            {
                card.failed_batch.get_or_insert(Batch {
                    draft,
                    requested: self.requested,
                });
            }
            card.discard_completed_batch();
        }
        output.status?;
        if unconfirmed {
            return Err("GPU change unconfirmed. Check unverified settings.".into());
        }
        if success {
            if matches!(self.change, Change::Clear(_)) && !cleared {
                return Err("The driver did not confirm the clock reset.".into());
            }
            return Ok("Changes applied".into());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(stderr
            .lines()
            .find(|line| line.starts_with("Failed"))
            .or_else(|| stderr.lines().find(|l| !l.is_empty()))
            .unwrap_or("Authorization cancelled.")
            .to_string())
    }
}

fn apply_command(
    exe: &Path,
    auth: Option<AuthHelper>,
    available: impl Fn(&str) -> bool,
) -> Result<Command, String> {
    let helper = match auth {
        Some(AuthHelper::Pkexec) => "pkexec",
        Some(AuthHelper::Sudo) => "sudo",
        Some(AuthHelper::Doas) => "doas",
        None => ["sudo", "doas"]
            .into_iter()
            .find(|name| available(name))
            .ok_or("Install sudo or doas, or configure --auth pkexec.")?,
    };
    let mut command = Command::new(helper);
    command.arg(exe).stdin(Stdio::inherit());
    Ok(command)
}

pub(super) struct TerminalInterruptGuard(libc::sigaction);
static TERMINAL_INTERRUPTED: AtomicBool = AtomicBool::new(false);

impl TerminalInterruptGuard {
    pub(super) fn install() -> io::Result<Self> {
        extern "C" fn interrupt_apply(_: libc::c_int) {
            TERMINAL_INTERRUPTED.store(true, Ordering::SeqCst);
        }
        TERMINAL_INTERRUPTED.store(false, Ordering::SeqCst);
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = interrupt_apply as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        let mut previous = std::mem::MaybeUninit::uninit();
        if unsafe { libc::sigaction(libc::SIGINT, &action, previous.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { previous.assume_init() }))
    }
}

impl Drop for TerminalInterruptGuard {
    fn drop(&mut self) {
        unsafe { libc::sigaction(libc::SIGINT, &self.0, std::ptr::null_mut()) };
    }
}

#[derive(Clone, Default)]
pub struct ApplyCancel(Arc<Mutex<CancelState>>);

#[derive(Default)]
enum CancelState {
    #[default]
    Starting,
    Requested,
    Running(Option<OwnedFd>),
}

impl ApplyCancel {
    pub fn interrupt(&self) -> Result<String, String> {
        let mut state = self.0.lock().unwrap();
        match &*state {
            CancelState::Starting | CancelState::Requested => *state = CancelState::Requested,
            CancelState::Running(Some(fd)) => pidfd_send_signal(fd, Signal::INT)
                .map_err(|_| "Cancel at the authorization prompt.")?,
            CancelState::Running(None) => return Err("Cancel at the authorization prompt.".into()),
        }
        Ok("Cancel requested. Waiting for the result…".into())
    }

    fn requested(&self) -> bool {
        matches!(*self.0.lock().unwrap(), CancelState::Requested)
            || TERMINAL_INTERRUPTED.load(Ordering::SeqCst)
    }

    fn attach(&self, child: &Child) {
        let pid = Pid::from_child(child);
        let fd = pidfd_open(pid, PidfdFlags::empty()).ok();
        let mut state = self.0.lock().unwrap();
        if matches!(*state, CancelState::Requested) || TERMINAL_INTERRUPTED.load(Ordering::SeqCst) {
            let _ = kill_process(pid, Signal::INT);
        }
        *state = CancelState::Running(fd);
    }
}

fn run_helper(mut command: Command, cancel: ApplyCancel) -> Result<HelperOutput, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    if cancel.requested() {
        return Err("Authorization cancelled.".into());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not start {program}. {e}"))?;
    cancel.attach(&child);
    let mut stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let errors = std::thread::Builder::new().spawn(move || read_pipe(stderr));
    let mut reports = Vec::new();
    let read = stdout.read_to_end(&mut reports);
    drop(stdout);
    let status = child.wait();
    let stderr = errors.and_then(|reader| {
        reader
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("Output reader stopped.")))
    });
    Ok(helper_output(&program, status, reports, read, stderr))
}

fn helper_output(
    program: &str,
    status: io::Result<ExitStatus>,
    stdout: Vec<u8>,
    read: io::Result<usize>,
    stderr: io::Result<Vec<u8>>,
) -> HelperOutput {
    let status = status
        .map_err(|e| format!("Could not wait for {program}. Check the GPU. {e}"))
        .and_then(|status| {
            read.as_ref()
                .and(stderr.as_ref())
                .map(|_| status)
                .map_err(|e| format!("Could not read the result of {program}. Check the GPU. {e}"))
        });
    HelperOutput {
        status,
        stdout,
        stdout_complete: read.is_ok(),
        stderr: stderr.unwrap_or_default(),
    }
}

fn read_pipe(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub fn apply(
    args: Vec<String>,
    auth: Option<AuthHelper>,
    cancel: ApplyCancel,
) -> Result<HelperOutput, String> {
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("nvidia_oc_apply");
    if !exe.is_file() {
        return Err("Install nvidia_oc_apply beside nvidia_oc_gui to apply changes.".into());
    }
    let mut command = apply_command(&exe, auth, |name| which::which(name).is_ok())?;
    command.args(args);
    run_helper(command, cancel)
}

pub fn sample(nvml: &Nvml, target: &GpuTarget) -> Sample {
    let Ok(gpu) = target.resolve(nvml) else {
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
        failed_batch: None,
        demo: true,
        target: GpuTarget {
            index,
            uuid: format!("DEMO-{index}"),
        },
        name: if first {
            "GeForce RTX 4070 Ti"
        } else {
            "GeForce RTX 3070"
        }
        .into(),
        current,
        draft: current,
        unconfirmed: HashSet::new(),
        edited: [false; 8],
        unverified: [false; GPU_MIN],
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
    let factor = if card.target.index == 0 { 1. } else { 0.76 };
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
    use crate::{
        gui::Desktop,
        writer::{Resets, Writer},
    };
    use clap::Parser;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn early_escape_skips_launch_or_interrupts_the_just_started_child() {
        let cancel = ApplyCancel::default();
        cancel.interrupt().unwrap();
        let err = run_helper(Command::new("missing-test-command"), cancel).unwrap_err();
        assert_eq!(err, "Authorization cancelled.");

        let cancel = ApplyCancel::default();
        let mut child = Command::new("sleep").arg("3").spawn().unwrap();
        cancel.interrupt().unwrap();
        cancel.attach(&child);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGINT));
    }

    #[test]
    fn errors_after_launch_identify_the_failed_stage() {
        let failed = || io::Error::other("test failure");
        let error = helper_output("helper", Err(failed()), vec![], Ok(0), Ok(vec![]))
            .status
            .unwrap_err();
        assert!(error.starts_with("Could not wait for helper."));
        for (out, err) in [(Err(failed()), Ok(vec![])), (Ok(0), Err(failed()))] {
            let error = helper_output("helper", Ok(ExitStatus::from_raw(0)), vec![], out, err)
                .status
                .unwrap_err();
            assert!(error.starts_with("Could not read the result of helper."));
        }
    }

    #[test]
    fn helper_start_failure_is_distinct_from_a_completed_request() {
        let dir = tempfile::tempdir().unwrap();
        let missing = Command::new(dir.path().join("missing"));
        let error = run_helper(missing, ApplyCancel::default()).unwrap_err();
        assert!(error.starts_with("Could not start "));
        let mut command = Command::new("sh");
        command.args(["-c", "printf report; printf denied >&2; exit 1"]);
        let output = run_helper(command, ApplyCancel::default()).unwrap();
        assert_eq!(output.status.unwrap().code(), Some(1));
        assert_eq!(output.stdout, b"report");
        assert_eq!(output.stderr, b"denied");
    }

    #[test]
    fn selected_helper_handles_both_apply_and_clear_even_with_pkexec_installed() {
        let exe = Path::new("/opt/GPU tools/nvidia_oc_apply");
        let mut card = live_card(0);
        card.edit(POWER, 245000);
        for helper in ["sudo", "doas", "pkexec"] {
            let auth = Desktop::try_parse_from(["nvidia_oc_gui", "--auth", helper])
                .unwrap()
                .auth;
            for clear in [None, Some(ClockDomain::Core), Some(ClockDomain::Memory)] {
                let (_, args) = card.submission(clear);
                let mut cmd = apply_command(exe, auth, |_| true).unwrap();
                cmd.args(&args);
                assert_eq!(cmd.get_program(), helper);
                let mut tokens = cmd.get_args();
                assert_eq!(tokens.next(), Some(exe.as_os_str()));
                assert!(tokens.eq(args.iter().map(std::ffi::OsStr::new)));
            }
        }
        assert!(Desktop::try_parse_from(["nvidia_oc_gui", "--auth", "other"]).is_err());
        assert!(Desktop::try_parse_from(["nvidia_oc_gui", "--demo", "--auth", "sudo"]).is_err());
    }

    #[test]
    fn desktop_starts_the_selected_helper_directly_for_cancellation() {
        let exe = Path::new("/opt/nvidia_oc_apply");
        let helpers = ["sudo", "doas"];
        for (i, helper) in helpers.iter().enumerate() {
            let cmd = apply_command(exe, None, |name| helpers[i..].contains(&name)).unwrap();
            assert_eq!(cmd.get_program(), *helper);
        }
        assert!(apply_command(exe, None, |_| false).is_err());
        assert!(apply_command(exe, None, |name| name == "pkexec").is_err());
        assert_eq!(
            apply_command(exe, Some(AuthHelper::Pkexec), |_| false)
                .unwrap()
                .get_program(),
            "pkexec"
        );
    }

    fn live_card(index: u32) -> Card {
        Card {
            demo: false,
            ..demo_card(index)
        }
    }

    fn parsed(card: &Card) -> Sets {
        let (sets, resets) = parse_submission(card, card.submission(None).1);
        assert_eq!(resets, Resets::default());
        sets
    }

    fn parse_submission(card: &Card, args: Vec<String>) -> (Sets, Resets) {
        let args = std::iter::once("nvidia_oc_apply".to_owned()).chain(args);
        let (target, sets, resets) = Writer::try_parse_from(args).unwrap().request().unwrap();
        assert_eq!(target, card.target);
        (sets, resets)
    }

    fn child_result(code: i32, completed: &[ClockDomain]) -> HelperOutput {
        let reports = completed.iter().flat_map(|&domain| {
            let setting = Setting::Clock(domain);
            [WriteReport::Started(setting), WriteReport::Applied(setting)]
        });
        reported_result(code, reports)
    }

    fn reported_result(code: i32, reports: impl IntoIterator<Item = WriteReport>) -> HelperOutput {
        let mut stdout = Vec::new();
        for report in reports {
            serde_json::to_writer(&mut stdout, &report).unwrap();
            stdout.push(b'\n');
        }
        HelperOutput {
            status: Ok(ExitStatus::from_raw(code << 8)),
            stdout,
            stdout_complete: true,
            stderr: b"Failed to apply a later setting".to_vec(),
        }
    }

    #[test]
    fn stderr_reader_failure_keeps_acknowledgments_and_readback_for_revert_and_save() {
        let mut cards = [live_card(0)];
        let card = &mut cards[0];
        card.edit(POWER, 220000);
        card.edit(CORE, 80);
        card.toggle_clock(ClockDomain::Core);
        let power = Setting::Scalar(Scalar::PowerLimit);
        let clock = Setting::Clock(ClockDomain::Core);
        let reports = reported_result(
            0,
            [
                WriteReport::Started(power),
                WriteReport::Applied(power),
                WriteReport::Started(clock),
                WriteReport::Applied(clock),
            ],
        )
        .stdout;
        let output = helper_output(
            "helper",
            Ok(ExitStatus::from_raw(0)),
            reports,
            Ok(0),
            Err(io::Error::other("stderr thread unavailable")),
        );
        let error = output.status.clone().unwrap_err();
        let mut readback = [None; 8];
        readback[CORE] = Some(75);
        let submission = card.submission(None).0;
        assert_eq!(
            submission.finish(&mut cards, Ok(output), Some(readback)),
            Err(error)
        );
        let card = &mut cards[0];
        assert!(!card.unverified(POWER));
        assert!(!card.unverified(CORE));
        assert!(card.unconfirmed.is_empty());
        card.revert();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup.json");
        card.save(&path).unwrap();
        let config: Config = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(config.sets[&0].power_limit, Some(220000));
        assert_eq!(config.sets[&0].freq_offset, Some(75));
        assert_eq!(config.sets[&0].max_clock, Some(2850));
    }

    #[test]
    fn complete_stdout_preserves_unstarted_writes_on_stderr_or_wait_failure() {
        let domain = ClockDomain::Core;
        let known = [Some(800), Some(2250)];
        for wait_failed in [false, true] {
            let mut cards = [live_card(0)];
            let card = &mut cards[0];
            card.current[domain.range()].copy_from_slice(&known);
            card.revert();
            card.edit(GPU_MIN, 900);
            card.edit(POWER, 220000);
            let (status, stderr) = if wait_failed {
                (Err(io::Error::other("wait failed")), Ok(vec![]))
            } else {
                (
                    Ok(ExitStatus::from_raw(1 << 8)),
                    Err(io::Error::other("stderr failed")),
                )
            };
            let output = helper_output("helper", status, vec![], Ok(0), stderr);
            let error = output.status.clone().unwrap_err();
            let submission = card.submission(None).0;
            assert_eq!(submission.finish(&mut cards, Ok(output), None), Err(error));
            let card = &mut cards[0];
            assert!(card.unconfirmed.is_empty());
            assert!(!card.unverified(POWER));
            assert_eq!(card.draft[GPU_MIN], Some(900));
            card.revert();
            assert_eq!(card.draft[domain.range()], known);
        }
    }

    #[test]
    fn truncated_stdout_keeps_completed_reports_and_marks_only_unknown_requests() {
        let mut cards = [live_card(0)];
        let card = &mut cards[0];
        card.edit(POWER, 220000);
        card.toggle_clock(ClockDomain::Core);
        card.toggle_clock(ClockDomain::Memory);
        let mut reports = child_result(0, &[ClockDomain::Core]).stdout;
        reports.extend_from_slice(b"{\"Started\":");
        let output = helper_output(
            "helper",
            Ok(ExitStatus::from_raw(0)),
            reports,
            Err(io::Error::other("pipe failed")),
            Ok(vec![]),
        );
        let error = output.status.clone().unwrap_err();
        let submission = card.submission(None).0;
        assert_eq!(submission.finish(&mut cards, Ok(output), None), Err(error));
        let card = &mut cards[0];
        assert_eq!(card.current[GPU_MIN + 1], Some(2850));
        assert_eq!(card.unconfirmed, HashSet::from([ClockDomain::Memory]));
        assert!(card.unverified(POWER));
        assert!(!card.unverified(TEMP));
        card.revert();
        assert_eq!(card.change_count(), 0);
        assert!(card.unverified(POWER));
    }

    #[test]
    fn standalone_clear_reconciles_reports_before_returning_a_wait_error() {
        let domain = ClockDomain::Core;
        for confirmed in [false, true] {
            let mut cards = [live_card(0)];
            cards[0].current[domain.range()].copy_from_slice(&[Some(800), Some(2250)]);
            cards[0].revert();
            cards[0].edit(CORE, 25);
            let reports = if confirmed {
                child_result(0, &[domain]).stdout
            } else {
                reported_result(1, [WriteReport::Started(Setting::Clock(domain))]).stdout
            };
            let output = helper_output(
                "helper",
                Err(io::Error::other("wait failed")),
                reports,
                Ok(0),
                Ok(vec![]),
            );
            let error = output.status.clone().unwrap_err();
            let submission = cards[0].submission(Some(domain)).0;
            assert_eq!(submission.finish(&mut cards, Ok(output), None), Err(error));
            assert_eq!(cards[0].unconfirmed.contains(&domain), !confirmed);
            assert_eq!(cards[0].current[domain.range()], [None, None]);
            assert_eq!(cards[0].draft[domain.range()], [None, None]);
            assert_eq!(parsed(&cards[0]).freq_offset, Some(25));
        }
    }

    #[test]
    fn recovery_clears_only_the_selected_clock_and_keeps_unsubmitted_edits() {
        for domain in [ClockDomain::Core, ClockDomain::Memory] {
            let mut card = demo_card(1);
            card.draft[CORE] = Some(125);
            let draft = card.draft;
            let (submission, args) = card.submission(Some(domain));
            assert_eq!(
                parse_submission(&card, args),
                (
                    Sets::default(),
                    Resets {
                        reset_clock: domain == ClockDomain::Core,
                        reset_mem_clock: domain == ClockDomain::Memory,
                    }
                )
            );
            submission
                .finish(
                    std::slice::from_mut(&mut card),
                    Ok(child_result(0, &[domain])),
                    None,
                )
                .unwrap();
            assert_eq!(card.current, demo_card(1).current);
            assert_eq!(card.draft, draft);
        }
    }

    #[test]
    fn standalone_reset_releases_only_the_confirmed_range_and_preserves_edits() {
        for domain in [ClockDomain::Core, ClockDomain::Memory] {
            let mut card = demo_card(1);
            card.current[GPU_MIN..].copy_from_slice(&[
                Some(800),
                Some(2250),
                Some(2000),
                Some(8500),
            ]);
            card.draft = card.current;
            card.draft[CORE] = Some(125);
            let mut expected = card.current;
            expected[domain.range()].fill(None);
            card.submission(Some(domain))
                .0
                .finish(
                    std::slice::from_mut(&mut card),
                    Ok(child_result(0, &[domain])),
                    None,
                )
                .unwrap();
            assert_eq!(card.current, expected);
            expected[CORE] = Some(125);
            assert_eq!(card.draft, expected);
        }
    }

    #[test]
    fn standalone_reset_preserves_a_pending_replacement_and_respects_rejection() {
        let mut cards = [demo_card(0)];
        cards[0].current[GPU_MIN..MEM_MIN].copy_from_slice(&[Some(800), Some(2250)]);
        cards[0].draft[GPU_MIN..MEM_MIN].copy_from_slice(&[Some(900), Some(2250)]);
        let domain = ClockDomain::Core;
        let mut rejected = child_result(1, &[]);
        serde_json::to_writer(
            &mut rejected.stdout,
            &WriteReport::Rejected(Setting::Clock(domain)),
        )
        .unwrap();
        assert!(cards[0]
            .submission(Some(domain))
            .0
            .finish(&mut cards, Ok(rejected), None)
            .is_err());
        assert_eq!(cards[0].current[domain.range()], [Some(800), Some(2250)]);
        assert_eq!(cards[0].draft[domain.range()], [Some(900), Some(2250)]);
        let reset = cards[0].submission(Some(domain)).0;
        cards[0].draft[GPU_MIN + 1] = Some(2100);
        assert!(reset
            .finish(&mut cards, Ok(child_result(1, &[domain])), None)
            .is_err());
        assert_eq!(cards[0].current[domain.range()], [None, None]);
        assert_eq!(cards[0].draft[domain.range()], [Some(900), Some(2100)]);
    }

    #[test]
    fn completion_cannot_update_a_replacement_gpu_at_the_same_index() {
        let mut card = live_card(0);
        card.edit(POWER, 220000);
        let submission = card.submission(None).0;
        let mut replacement = live_card(0);
        replacement.target.uuid = "GPU-replacement".into();
        let original = replacement.current;
        let result = submission.finish(
            std::slice::from_mut(&mut replacement),
            Ok(child_result(0, &[])),
            Some(card.draft),
        );
        assert!(result.is_err());
        assert_eq!(replacement.current, original);
        assert_eq!(replacement.draft, original);
    }

    #[test]
    fn completion_uses_submitted_gpu_and_snapshot() {
        let mut cards = [demo_card(0), demo_card(1)];
        cards[0].draft[MEMORY] = Some(350);
        cards[1].draft[GPU_MIN..=GPU_MIN + 1].copy_from_slice(&[Some(800), Some(2200)]);
        let submission = cards[1].submission(None).0;
        let mut readback = cards[1].current;
        readback[POWER] = Some(180000);
        cards[1].draft[GPU_MIN] = Some(900);
        cards.swap(0, 1);
        submission
            .finish(
                &mut cards,
                Ok(child_result(0, &[ClockDomain::Core])),
                Some(readback),
            )
            .unwrap();
        assert_eq!(cards[0].current[GPU_MIN], Some(800));
        assert_eq!(cards[0].current[POWER], Some(180000));
        assert_eq!(cards[0].draft[GPU_MIN], Some(900));
        assert_eq!(cards[1].current, demo_card(0).current);
        assert_eq!(cards[1].draft[MEMORY], Some(350));
    }

    #[test]
    fn incomplete_readback_preserves_applied_settings_in_saved_profile() {
        let mut card = demo_card(0);
        card.draft[CORE] = Some(75);
        let mut readback = card.current;
        readback[CORE] = None;
        readback[TEMP] = Some(78);
        card.submission(None)
            .0
            .finish(
                std::slice::from_mut(&mut card),
                Ok(child_result(0, &[])),
                Some(readback),
            )
            .unwrap();
        assert_eq!(card.current[CORE], Some(75));
        assert_eq!(card.current[TEMP], Some(78));
        assert_eq!(card.draft, card.current);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        card.save(&path).unwrap();
        let mut loaded = demo_card(0);
        loaded.load(&path).unwrap();
        assert_eq!(loaded.draft, card.current);
    }

    #[test]
    fn restaging_restores_the_original_grant_after_a_smaller_retry_is_denied() {
        let mut cards = [live_card(0)];
        cards[0].edit(CORE, 75);
        cards[0].edit(MEMORY, 200);
        let (submission, original) = cards[0].submission(None);
        let core = Setting::Scalar(Scalar::CoreOffset);
        let memory = Setting::Scalar(Scalar::MemoryOffset);
        let partial = reported_result(
            1,
            [
                WriteReport::Started(core),
                WriteReport::Applied(core),
                WriteReport::Started(memory),
                WriteReport::Rejected(memory),
            ],
        );
        let mut readback = cards[0].current;
        readback[CORE] = Some(70);
        readback[POWER] = Some(210000);
        assert!(submission
            .finish(&mut cards, Ok(partial), Some(readback))
            .is_err());
        assert_eq!(parsed(&cards[0]).freq_offset, None);
        let (retry, smaller) = cards[0].submission(None);
        assert_ne!(smaller, original);
        assert!(retry
            .finish(&mut cards, Ok(child_result(1, &[])), None)
            .is_err());
        let card = &mut cards[0];
        assert!(card.can_restage());
        card.restage();
        assert_eq!(card.current, readback);
        assert_eq!(card.draft[POWER], Some(210000));
        assert_eq!(card.submission(None).1, original);
        assert!(!card.can_restage());
        card.revert();
        assert_eq!(card.change_count(), 0);
    }

    #[test]
    fn new_edits_and_revert_discard_the_failed_batch() {
        for action in 0..3 {
            let mut cards = [live_card(0)];
            cards[0].toggle_clock(ClockDomain::Core);
            cards[0].toggle_clock(ClockDomain::Memory);
            let submission = cards[0].submission(None).0;
            let result = child_result(1, &[ClockDomain::Core]);
            assert!(submission.finish(&mut cards, Ok(result), None).is_err());
            assert!(cards[0].can_restage());
            match action {
                0 => cards[0].edit(CORE, 50),
                1 => cards[0].toggle_clock(ClockDomain::Memory),
                _ => cards[0].revert(),
            }
            assert!(!cards[0].can_restage());
        }
    }

    #[test]
    fn incomplete_readback_after_failure_allows_retry() {
        let mut card = demo_card(0);
        card.draft[CORE] = Some(75);
        card.draft[MEMORY] = Some(200);
        let mut readback = card.current;
        readback[CORE] = Some(75);
        readback[MEMORY] = None;
        let result = card.submission(None).0.finish(
            std::slice::from_mut(&mut card),
            Ok(child_result(1, &[])),
            Some(readback),
        );
        assert!(result.is_err());
        assert_eq!(card.current[MEMORY], Some(0));
        card.validate_draft().unwrap();
        assert_eq!(parsed(&card).freq_offset, None);
        assert_eq!(parsed(&card).mem_offset, Some(200));
    }

    #[test]
    fn restoring_acknowledged_values_after_partial_failure_sends_the_old_values() {
        let mut cards = [live_card(0)];
        let before = cards[0].current;
        cards[0].draft[..GPU_MIN].copy_from_slice(&[Some(75), Some(200), Some(220000), Some(76)]);
        let applied = cards[0].draft;
        let reports = [
            Scalar::CoreOffset,
            Scalar::MemoryOffset,
            Scalar::PowerLimit,
            Scalar::TargetTemperature,
        ]
        .into_iter()
        .flat_map(|field| {
            let setting = Setting::Scalar(field);
            [WriteReport::Started(setting), WriteReport::Applied(setting)]
        });
        let result = reported_result(1, reports);
        assert!(cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(result), Some([None; 8]))
            .is_err());
        assert_eq!(cards[0].current, applied);
        cards[0].draft = before;
        assert_eq!(
            parsed(&cards[0]),
            Sets {
                freq_offset: Some(0),
                mem_offset: Some(0),
                power_limit: Some(285000),
                target_temp: Some(83),
                ..Default::default()
            }
        );
    }

    #[test]
    fn partial_failure_uses_measured_values_and_leaves_rejected_edits_pending() {
        let mut cards = [live_card(0)];
        cards[0].draft[CORE] = Some(75);
        cards[0].draft[MEMORY] = Some(200);
        let core = Setting::Scalar(Scalar::CoreOffset);
        let memory = Setting::Scalar(Scalar::MemoryOffset);
        let result = reported_result(
            1,
            [
                WriteReport::Started(core),
                WriteReport::Applied(core),
                WriteReport::Started(memory),
                WriteReport::Rejected(memory),
            ],
        );
        let mut readback = [None; 8];
        readback[CORE] = Some(70);
        assert!(cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(result), Some(readback))
            .is_err());
        assert_eq!(cards[0].current[CORE], Some(70));
        assert_eq!(cards[0].current[MEMORY], Some(0));
        assert_eq!(parsed(&cards[0]).mem_offset, Some(200));
        cards[0].revert();
        assert_eq!(cards[0].draft[CORE], Some(70));
        assert_eq!(cards[0].draft[MEMORY], Some(0));
    }

    #[test]
    fn save_keeps_acknowledged_power_when_only_its_readback_fails() {
        let mut cards = [live_card(0)];
        let power = Setting::Scalar(Scalar::PowerLimit);
        cards[0].edit(POWER, 220000);
        let result = reported_result(
            0,
            [WriteReport::Started(power), WriteReport::Applied(power)],
        );
        let mut readback = cards[0].current;
        readback[POWER] = None;
        cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(result), Some(readback))
            .unwrap();
        assert_eq!(cards[0].current[POWER], Some(220000));
        assert_eq!(cards[0].draft[POWER], Some(220000));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup.json");
        cards[0].save(&path).unwrap();
        let config: Config = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(config.sets[&0].power_limit, Some(220000));
    }

    #[test]
    fn explicitly_entered_cached_values_are_sent_until_applied_or_reverted() {
        let mut cards = [live_card(0)];
        for i in 0..GPU_MIN {
            let value = cards[0].current[i].unwrap();
            cards[0].edit(i, value);
            assert_eq!(cards[0].change_count(), 1);
            assert_eq!(values(parsed(&cards[0]))[i], Some(value));
            cards[0].revert();
            assert_eq!(cards[0].change_count(), 0);
        }
        cards[0].edit(POWER, 285000);
        cards[0].edit(CORE, 75);
        assert_eq!(
            parsed(&cards[0]),
            Sets {
                power_limit: Some(285000),
                freq_offset: Some(75),
                ..Default::default()
            }
        );
        let core = Setting::Scalar(Scalar::CoreOffset);
        let power = Setting::Scalar(Scalar::PowerLimit);
        let result = reported_result(
            1,
            [
                WriteReport::Started(core),
                WriteReport::Applied(core),
                WriteReport::Started(power),
                WriteReport::Rejected(power),
            ],
        );
        let readback = cards[0].draft;
        assert!(cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(result), Some(readback))
            .is_err());
        assert_eq!(
            parsed(&cards[0]),
            Sets {
                power_limit: Some(285000),
                ..Default::default()
            }
        );
        let result = reported_result(
            0,
            [WriteReport::Started(power), WriteReport::Applied(power)],
        );
        cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(result), None)
            .unwrap();
        assert_eq!(cards[0].change_count(), 0);
    }

    #[test]
    fn loaded_values_matching_the_display_still_require_a_writable_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup.json");
        fs::write(&path, r#"{"sets":{"0":{"powerLimit":285000}}}"#).unwrap();
        let mut card = live_card(0);
        card.load(&path).unwrap();
        assert_eq!(parsed(&card).power_limit, Some(285000));
        card.ranges[POWER] = (0, 0);
        assert!(card.validate_draft().is_err());
        card.revert();
        card.edit(CORE, 25);
        card.validate_draft().unwrap();
        assert!(card.load(&path).is_err());
        assert_eq!(parsed(&card).freq_offset, Some(25));
        assert_eq!(parsed(&card).power_limit, None);
    }

    #[test]
    fn reverted_unverified_power_is_omitted_until_explicitly_chosen() {
        let mut cards = [live_card(0)];
        let power = Setting::Scalar(Scalar::PowerLimit);
        cards[0].edit(POWER, 220000);
        let result = reported_result(1, [WriteReport::Started(power)]);
        assert!(cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(result), None)
            .is_err());
        cards[0].revert();
        cards[0].edit(CORE, 75);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup.json");
        let saved = || {
            let config: Config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            config.sets[&0]
        };
        assert_eq!(cards[0].save(&path).unwrap(), SaveOutcome::SkippedSnapshots);
        assert_eq!(saved().power_limit, None);
        assert_eq!(saved().freq_offset, Some(75));
        fs::write(&path, r#"{"sets":{"0":{"powerLimit":245000}}}"#).unwrap();
        assert_eq!(cards[0].save(&path).unwrap(), SaveOutcome::SkippedSnapshots);
        assert_eq!(saved().power_limit, Some(245000));
        assert_eq!(saved().freq_offset, Some(75));
        cards[0].edit(POWER, 285000);
        assert_eq!(cards[0].save(&path).unwrap(), SaveOutcome::Saved);
        assert_eq!(saved().power_limit, Some(285000));
    }

    #[test]
    fn interrupted_scalar_write_allows_explicit_restore_after_revert() {
        let mut cards = [live_card(0)];
        let power = Setting::Scalar(Scalar::PowerLimit);
        cards[0].edit(POWER, 220000);
        let result = reported_result(1, [WriteReport::Started(power)]);
        let mut readback = cards[0].current;
        readback[POWER] = None;
        assert!(cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(result), Some(readback))
            .is_err());
        cards[0].revert();
        assert!(cards[0].unverified(POWER));
        assert_eq!(cards[0].change_count(), 0);
        cards[0].edit(CORE, 25);
        assert_eq!(parsed(&cards[0]).power_limit, None);
        cards[0].revert();
        cards[0].edit(POWER, 285000);
        assert_eq!(cards[0].change_count(), 1);
        assert_eq!(parsed(&cards[0]).power_limit, Some(285000));
        let result = reported_result(
            0,
            [WriteReport::Started(power), WriteReport::Applied(power)],
        );
        cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(result), None)
            .unwrap();
        assert!(!cards[0].unverified(POWER));
        assert_eq!(cards[0].change_count(), 0);
    }

    #[test]
    fn interrupted_clock_write_stays_unverified_through_revert_until_cleared() {
        let mut cards = [demo_card(0)];
        cards[0].draft[GPU_MIN..].copy_from_slice(&[Some(800), Some(2250), Some(2000), Some(8500)]);
        let mut output = child_result(1, &[ClockDomain::Core]);
        serde_json::to_writer(
            &mut output.stdout,
            &WriteReport::Started(Setting::Clock(ClockDomain::Memory)),
        )
        .unwrap();
        output.stdout.extend_from_slice(b"\n{\"Applied\":");
        let error = cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(output), None)
            .unwrap_err();
        assert!(error.contains("unconfirmed"));
        let card = &mut cards[0];
        assert_eq!(parsed(card).min_mem_clock, Some(2000));
        card.draft = card.current;
        assert_eq!(card.current[GPU_MIN..], [Some(800), Some(2250), None, None]);
        assert_eq!(card.unconfirmed, HashSet::from([ClockDomain::Memory]));
        card.draft[CORE] = Some(25);
        card.submission(None)
            .0
            .finish(&mut cards, Ok(child_result(0, &[])), None)
            .unwrap();
        assert!(cards[0].unconfirmed.contains(&ClockDomain::Memory));
        cards[0]
            .submission(Some(ClockDomain::Memory))
            .0
            .finish(
                &mut cards,
                Ok(child_result(0, &[ClockDomain::Memory])),
                None,
            )
            .unwrap();
        assert!(cards[0].unconfirmed.is_empty());
        assert_eq!(cards[0].current[GPU_MIN], Some(800));
    }

    #[test]
    fn rejected_reset_keeps_the_known_range_but_interrupted_reset_invalidates_it() {
        let mut cards = [demo_card(0)];
        cards[0].current[GPU_MIN..MEM_MIN].copy_from_slice(&[Some(800), Some(2250)]);
        let mut interrupted = child_result(1, &[]);
        serde_json::to_writer(
            &mut interrupted.stdout,
            &WriteReport::Started(Setting::Clock(ClockDomain::Core)),
        )
        .unwrap();
        let mut rejected = interrupted.clone();
        rejected.stdout.push(b'\n');
        serde_json::to_writer(
            &mut rejected.stdout,
            &WriteReport::Rejected(Setting::Clock(ClockDomain::Core)),
        )
        .unwrap();
        assert!(cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(rejected), None)
            .is_err());
        assert_eq!(cards[0].current[GPU_MIN], Some(800));
        assert!(cards[0].unconfirmed.is_empty());
        assert!(cards[0]
            .submission(None)
            .0
            .finish(&mut cards, Ok(interrupted), None)
            .is_err());
        assert_eq!(cards[0].current[GPU_MIN..MEM_MIN], [None, None]);
        assert!(cards[0].unconfirmed.contains(&ClockDomain::Core));
    }

    #[test]
    fn failed_memory_lock_leaves_successful_core_lock_releasable() {
        let mut cards = [demo_card(0)];
        cards[0].draft[GPU_MIN..].copy_from_slice(&[Some(900), Some(2200), Some(2000), Some(8500)]);
        let submission = cards[0].submission(None).0;
        let result = child_result(1, &[ClockDomain::Core]);
        let readback = cards[0].current;
        assert!(submission
            .finish(&mut cards, Ok(result), Some(readback))
            .is_err());
        let card = &mut cards[0];
        assert_eq!(card.current[GPU_MIN..], [Some(900), Some(2200), None, None]);
        assert_eq!(parsed(card).min_mem_clock, Some(2000));
        assert_eq!(parsed(card).min_clock, None);
        card.draft = card.current;
        card.draft[GPU_MIN..=GPU_MIN + 1].fill(None);
        assert_eq!(card.reset_domains(), Some("core clock lock"));
        assert_eq!(
            parse_submission(card, card.submission(None).1),
            (
                Sets::default(),
                Resets {
                    reset_clock: true,
                    ..Default::default()
                }
            )
        );
    }

    #[test]
    fn mixed_request_retries_only_the_rejected_reset_after_partial_failure() {
        let mut cards = [demo_card(0)];
        cards[0].current[GPU_MIN..].copy_from_slice(&[
            Some(900),
            Some(2200),
            Some(2000),
            Some(8500),
        ]);
        cards[0].draft[TEMP] = Some(76);
        let (submission, args) = cards[0].submission(None);
        assert_eq!(args[0], "apply-with-reset");
        let (sets, resets) = parse_submission(&cards[0], args.clone());
        assert_eq!(sets.target_temp, Some(76));
        assert!(resets.reset_clock && resets.reset_mem_clock);
        let temp = Setting::Scalar(Scalar::TargetTemperature);
        let core = Setting::Clock(ClockDomain::Core);
        let memory = Setting::Clock(ClockDomain::Memory);
        let result = reported_result(
            1,
            [
                WriteReport::Started(temp),
                WriteReport::Applied(temp),
                WriteReport::Started(core),
                WriteReport::Applied(core),
                WriteReport::Started(memory),
                WriteReport::Rejected(memory),
            ],
        );
        assert!(submission.finish(&mut cards, Ok(result), None).is_err());
        assert_eq!(cards[0].current[TEMP], Some(76));
        assert_eq!(
            cards[0].current[GPU_MIN..],
            [None, None, Some(2000), Some(8500)]
        );
        let (_, retry) = cards[0].submission(None);
        assert_eq!(retry[0], "clear");
        assert_eq!(
            parse_submission(&cards[0], retry),
            (
                Sets::default(),
                Resets {
                    reset_clock: false,
                    reset_mem_clock: true,
                }
            )
        );
        cards[0].restage();
        assert_eq!(cards[0].submission(None).1, args);
        assert_eq!(
            cards[0].reset_domains(),
            Some("core and memory clock locks")
        );
    }

    #[test]
    fn batch_survives_other_clock_recovery_until_the_interrupted_reset_is_confirmed() {
        for memory_in_batch in [false, true] {
            let mut cards = [live_card(0)];
            cards[0].current[GPU_MIN..MEM_MIN].copy_from_slice(&[Some(800), Some(2000)]);
            if memory_in_batch {
                cards[0].current[MEM_MIN..].copy_from_slice(&[Some(2000), Some(8500)]);
            }
            cards[0].edit(POWER, 220000);
            let (submission, original) = cards[0].submission(None);
            let power = Setting::Scalar(Scalar::PowerLimit);
            let interrupted = reported_result(
                1,
                [
                    WriteReport::Started(power),
                    WriteReport::Applied(power),
                    WriteReport::Started(Setting::Clock(ClockDomain::Core)),
                ],
            );
            assert!(submission
                .finish(&mut cards, Ok(interrupted), None)
                .is_err());
            assert!(cards[0].can_restage());

            let clear_only = (!memory_in_batch).then_some(ClockDomain::Memory);
            let (retry, args) = cards[0].submission(clear_only);
            assert_eq!(args[0], "clear");
            assert_eq!(args.last().unwrap(), "--reset-mem-clock");
            retry
                .finish(
                    &mut cards,
                    Ok(child_result(0, &[ClockDomain::Memory])),
                    None,
                )
                .unwrap();
            assert_eq!(cards[0].unconfirmed, HashSet::from([ClockDomain::Core]));
            assert_eq!(cards[0].change_count(), 0);
            assert!(cards[0].can_restage());

            if memory_in_batch {
                cards[0]
                    .submission(Some(ClockDomain::Core))
                    .0
                    .finish(&mut cards, Ok(child_result(0, &[ClockDomain::Core])), None)
                    .unwrap();
                assert!(cards[0].unconfirmed.is_empty());
                assert!(!cards[0].can_restage());
            } else {
                cards[0].restage();
                assert_eq!(cards[0].submission(None).1, original);
                assert_eq!(cards[0].reset_domains(), Some("core clock lock"));
            }
        }
    }

    #[test]
    fn interrupted_reset_requires_explicit_restage_even_after_repeated_failure() {
        let mut cards = [live_card(0)];
        cards[0].current[GPU_MIN..MEM_MIN].copy_from_slice(&[Some(800), Some(2000)]);
        cards[0].edit(POWER, 220000);
        let original = cards[0].submission(None).1;
        let power = Setting::Scalar(Scalar::PowerLimit);
        let reset = Setting::Clock(ClockDomain::Core);
        for _ in 0..2 {
            let (submission, args) = cards[0].submission(None);
            assert_eq!(args, original);
            assert_eq!(cards[0].reset_domains(), Some("core clock lock"));
            let interrupted = reported_result(
                1,
                [
                    WriteReport::Started(power),
                    WriteReport::Applied(power),
                    WriteReport::Started(reset),
                ],
            );
            assert!(submission
                .finish(&mut cards, Ok(interrupted), None)
                .is_err());
            assert!(cards[0].unconfirmed.contains(&ClockDomain::Core));
            assert_eq!(cards[0].reset_domains(), None);
            assert_eq!(cards[0].change_count(), 0);
            assert!(cards[0].can_restage());
            cards[0].restage();
        }
    }

    #[test]
    fn profile_actions_reject_named_pipes_and_links_to_them() {
        let directory = tempfile::tempdir().unwrap();
        let pipe = directory.path().join("pipe");
        let link = directory.path().join("link");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &pipe,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        std::os::unix::fs::symlink(&pipe, &link).unwrap();
        let mut card = live_card(0);
        for path in [&pipe, &link] {
            assert!(card.load(path).unwrap_err().contains("regular file"));
            assert!(card.save(path).unwrap_err().contains("regular file"));
        }
    }

    #[test]
    fn demo_profiles_round_trip_without_becoming_live_startup_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.json");
        let mut card = demo_card(0);
        card.draft[CORE] = Some(125);
        card.save(&path).unwrap();
        demo_card(1).save(&path).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(serde_json::from_slice::<Config>(&bytes).is_err());
        assert!(live_card(0).load(&path).is_err());
        assert!(live_card(0).save(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let mut loaded = demo_card(0);
        loaded.load(&path).unwrap();
        assert_eq!(loaded.draft, card.draft);
    }

    #[test]
    fn demo_cannot_load_or_overwrite_a_live_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup.json");
        let original = r#"{"sets":{"0":{"freqOffset":40}}}"#;
        fs::write(&path, original).unwrap();
        let mut demo = demo_card(0);
        assert!(demo.save(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(demo.load(&path).is_err());
        assert_eq!(demo.current, demo.draft);
    }

    #[test]
    fn saving_never_splits_hard_linked_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let startup = dir.path().join("startup.json");
        live_card(0).save(&path).unwrap();
        fs::hard_link(&path, &startup).unwrap();
        let original = fs::read(&path).unwrap();
        assert!(live_card(1).save(&path).unwrap_err().contains("hard link"));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read(&startup).unwrap(), original);
    }

    #[test]
    fn replacement_with_a_different_selinux_label_is_rejected() {
        let file = tempfile::tempfile().unwrap();
        let mut required = ProfileAccess::read(&file).unwrap();
        required.selinux = Some(b"system_u:object_r:gpu_profile_t:s0\0".to_vec());
        required.mode = 0o640;
        let before = file.metadata().unwrap().mode();
        assert!(required
            .apply(&file)
            .unwrap_err()
            .to_string()
            .contains("SELinux"));
        assert_eq!(file.metadata().unwrap().mode(), before);
    }

    #[test]
    fn replacing_a_shared_profile_preserves_access() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        live_card(0).save(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let before = fs::metadata(&path).unwrap();
        live_card(1).save(&path).unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.mode(), before.mode());
        assert_eq!(after.uid(), before.uid());
        assert_eq!(after.gid(), before.gid());
        live_card(1).load(&path).unwrap();
    }

    #[test]
    fn saving_through_a_link_locks_and_updates_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profiles");
        fs::create_dir(&profiles).unwrap();
        let target = profiles.join("startup.json");
        let link = dir.path().join("profile.json");
        std::os::unix::fs::symlink("profiles/startup.json", &link).unwrap();
        let card = live_card(1);
        assert!(card.save(&link).is_err());
        assert!(link.is_symlink());
        live_card(0).save(&target).unwrap();
        let lock = ProfileDirectoryLock::acquire(&profiles).unwrap();
        assert!(card.save(&link).is_err());
        drop(lock);
        card.save(&link).unwrap();
        assert!(link.is_symlink());
        let config: Config = serde_json::from_slice(&fs::read(target).unwrap()).unwrap();
        assert_eq!(config.sets[&0].power_limit, Some(285000));
        assert_eq!(config.sets[&1].power_limit, Some(200000));
    }

    #[test]
    fn competing_save_preserves_the_first_writers_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let lock = ProfileDirectoryLock::acquire(dir.path()).unwrap();
        let _inherited = lock.0.try_clone().unwrap();
        let card = live_card(1);
        assert!(card.save(&path).is_err());
        assert!(!path.exists());
        fs::write(&path, r#"{"sets":{"0":{"freqOffset":125}}}"#).unwrap();
        drop(lock);
        card.save(&path).unwrap();
        let config: Config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(config.sets[&0].freq_offset, Some(125));
        assert_eq!(config.sets[&1].power_limit, Some(200000));
    }

    #[test]
    fn explicitly_restoring_cached_clocks_resends_only_the_requested_pairs() {
        let mut cards = [live_card(0)];
        let card = &mut cards[0];
        card.current[GPU_MIN..].copy_from_slice(&[Some(800), Some(2250), Some(2000), Some(8500)]);
        card.revert();
        for i in GPU_MIN..card.current.len() {
            card.edit(i, card.current[i].unwrap());
            assert_eq!(card.change_count(), 1);
            let expected = if i < MEM_MIN {
                Sets {
                    min_clock: Some(800),
                    max_clock: Some(2250),
                    ..Default::default()
                }
            } else {
                Sets {
                    min_mem_clock: Some(2000),
                    max_mem_clock: Some(8500),
                    ..Default::default()
                }
            };
            assert_eq!(parsed(card), expected);
            card.revert();
            assert_eq!(card.change_count(), 0);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup.json");
        fs::write(&path, r#"{"sets":{"0":{"minClock":800,"maxClock":2250,"minMemClock":2000,"maxMemClock":8500}}}"#).unwrap();
        card.load(&path).unwrap();
        card.edit(TEMP, 75);
        assert_eq!(
            parsed(card),
            Sets {
                min_clock: Some(800),
                max_clock: Some(2250),
                min_mem_clock: Some(2000),
                max_mem_clock: Some(8500),
                target_temp: Some(75),
                ..Default::default()
            }
        );
        let submission = card.submission(None).0;
        assert!(submission
            .finish(&mut cards, Ok(child_result(1, &[ClockDomain::Core])), None)
            .is_err());
        assert_eq!(
            parsed(&cards[0]),
            Sets {
                min_mem_clock: Some(2000),
                max_mem_clock: Some(8500),
                target_temp: Some(75),
                ..Default::default()
            }
        );
    }

    #[test]
    fn disabling_a_new_lock_cancels_the_edit_without_requesting_a_reset() {
        let mut card = live_card(0);
        for domain in [ClockDomain::Core, ClockDomain::Memory] {
            card.toggle_clock(domain);
            card.edit(domain.range().start, 900);
            card.toggle_clock(domain);
            assert_eq!(card.change_count(), 0);
            assert_eq!(card.reset_domains(), None);
            card.edit(CORE, 25);
            assert_eq!(
                parsed(&card),
                Sets {
                    freq_offset: Some(25),
                    ..Default::default()
                }
            );
            card.revert();
        }
    }

    #[test]
    fn non_writable_snapshots_are_omitted_without_overwriting_saved_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let mut card = live_card(0);
        card.ranges[POWER] = (0, 0);
        card.ranges[TEMP] = (65, 80);
        card.edit(CORE, 45);
        assert_eq!(card.save(&path).unwrap(), SaveOutcome::SkippedSnapshots);
        card.revert();
        card.load(&path).unwrap();
        let edits = parsed(&card);
        assert_eq!(edits.freq_offset, Some(45));
        assert_eq!(edits.power_limit, None);
        assert_eq!(edits.target_temp, None);
        fs::write(
            &path,
            r#"{"sets":{"0":{"powerLimit":245000,"targetTemp":75},"1":{"freqOffset":10}}}"#,
        )
        .unwrap();
        card.save(&path).unwrap();
        let config: Config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(config.sets[&0].power_limit, Some(245000));
        assert_eq!(config.sets[&0].target_temp, Some(75));
        assert_eq!(config.sets[&1].freq_offset, Some(10));
        card.edit(POWER, 285000);
        assert!(card.save(&path).is_err());
    }

    #[test]
    fn only_edits_are_sent_and_clocks_are_always_paired() {
        let mut card = live_card(1);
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
            parse_submission(&card, card.submission(None).1),
            (
                Sets::default(),
                Resets {
                    reset_clock: true,
                    reset_mem_clock: true,
                }
            )
        );
    }

    #[test]
    fn invalid_retained_clock_ranges_leave_the_original_profile_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup.json");
        let mut card = live_card(0);
        card.draft[CORE] = Some(50);
        for entry in [
            r#"{"minClock":800}"#,
            r#"{"maxMemClock":8500}"#,
            r#"{"minClock":1800,"maxClock":900}"#,
            r#"{"minMemClock":0,"maxMemClock":0}"#,
            r#"{"minClock":0,"maxClock":9999}"#,
        ] {
            let original = format!(r#"{{"sets":{{"0":{entry}}}}}"#);
            fs::write(&path, &original).unwrap();
            assert!(card.save(&path).is_err(), "{entry}");
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
        card.draft[GPU_MIN..MEM_MIN].copy_from_slice(&[Some(800), Some(2200)]);
        card.save(&path).unwrap();
        let mut loaded = live_card(0);
        loaded.load(&path).unwrap();
        assert_eq!(loaded.draft, card.draft);
    }

    #[test]
    fn saving_a_fresh_draft_keeps_unavailable_values_and_existing_clock_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("startup.json");
        let mut startup = live_card(0);
        startup.draft[GPU_MIN..].copy_from_slice(&[Some(800), Some(2250), Some(2000), Some(8500)]);
        startup.draft[TEMP] = Some(75);
        startup.draft[POWER] = Some(245000);
        assert_eq!(startup.save(&path).unwrap(), SaveOutcome::Saved);
        let mut fresh = live_card(0);
        fresh.current[TEMP] = None;
        fresh.draft[TEMP] = None;
        fresh.current[POWER] = None;
        fresh.draft[POWER] = None;
        fresh.draft[CORE] = Some(110);
        assert_eq!(fresh.save(&path).unwrap(), SaveOutcome::KeptExistingValues);
        let mut loaded = live_card(0);
        loaded.load(&path).unwrap();
        startup.draft[CORE] = Some(110);
        assert_eq!(loaded.draft, startup.draft);

        fresh.draft[GPU_MIN..GPU_MIN + 2].copy_from_slice(&[Some(600), Some(2100)]);
        fresh.save(&path).unwrap();
        loaded.load(&path).unwrap();
        assert_eq!(
            loaded.draft[GPU_MIN..],
            [Some(600), Some(2100), Some(2000), Some(8500)]
        );
    }

    #[test]
    fn save_and_load_preserve_all_settings_and_other_gpus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let mut card = live_card(0);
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
        live_card(1).save(&path).unwrap();
        let mut other = live_card(0);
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
        let mut card = live_card(0);
        assert!(card.load(&path).unwrap_err().contains("P0-only"));
        assert_eq!(card.current, card.draft);
        assert!(card.save(&path).unwrap_err().contains("P0-only"));
        assert_eq!(fs::read_to_string(&path).unwrap(), profile);
        live_card(1).save(&path).unwrap();
        let config: Config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(config.sets[&0].p0_only);
        assert_eq!(config.sets[&0].freq_offset, Some(100));
    }

    #[test]
    fn reject_invalid_profiles_without_modifying_draft() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.json");
        let mut card = live_card(0);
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
