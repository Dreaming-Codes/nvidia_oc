use nvml_wrapper::{
    enum_wrappers::device::{Clock, PerformanceState},
    struct_wrappers::device::ClockOffset,
    Device,
};

const P0: PerformanceState = PerformanceState::Zero;

struct Change {
    clock: Clock,
    target: i32,
    original: i32,
    lower: Vec<(PerformanceState, i32)>,
}

trait Offsets {
    fn read(&self, clock: Clock, state: PerformanceState) -> Result<ClockOffset, String>;
    fn set_p0(&mut self, clock: Clock, offset: i32) -> Result<(), String>;
}

impl Offsets for Device<'_> {
    fn read(&self, clock: Clock, state: PerformanceState) -> Result<ClockOffset, String> {
        self.clock_offset(clock, state)
            .map_err(|e| format!("Cannot read P{} {clock:?} offset: {e}", state.as_c()))
    }

    fn set_p0(&mut self, clock: Clock, offset: i32) -> Result<(), String> {
        self.set_clock_offset(clock, P0, offset)
            .map_err(|e| format!("Cannot set P0 {clock:?} offset: {e}"))
    }
}

impl Change {
    fn prepare(
        device: &impl Offsets,
        states: &[PerformanceState],
        clock: Clock,
        target: i32,
    ) -> Result<Self, String> {
        let current = device.read(clock, P0)?;
        let (min, max) = (current.min_clock_offset_mhz, current.max_clock_offset_mhz);
        if !(min..=max).contains(&target) {
            return Err(format!(
                "P0 {clock:?} offset {target} MHz is outside the allowed range {min}..={max} MHz"
            ));
        }

        let mut lower = Vec::new();
        for &state in states {
            if state != P0 {
                lower.push((state, device.read(clock, state)?.clock_offset_mhz));
            }
        }
        Ok(Self {
            clock,
            target,
            original: current.clock_offset_mhz,
            lower,
        })
    }

    fn verify(&self, device: &impl Offsets, expected_p0: i32) -> Result<(), String> {
        let clock = self.clock;
        for (state, expected) in
            std::iter::once((P0, expected_p0)).chain(self.lower.iter().copied())
        {
            let actual = device.read(clock, state)?.clock_offset_mhz;
            if actual != expected {
                return Err(format!(
                    "P{} {clock:?} offset read back as {actual} MHz, expected {expected} MHz",
                    state.as_c()
                ));
            }
        }
        Ok(())
    }
}

// Only write P0, even when a driver appears to have changed other states.
fn rollback(device: &mut impl Offsets, applied: &[Change], mut error: String) -> String {
    for change in applied.iter().rev() {
        let clock = change.clock;
        let result = device
            .set_p0(clock, change.original)
            .and_then(|_| change.verify(device, change.original));
        if let Err(e) = result {
            error.push_str(&format!(". Failed to restore {clock:?} offsets: {e}"));
        }
    }
    error
}

pub fn apply(device: &mut Device, core: Option<i32>, memory: Option<i32>) -> Result<(), String> {
    let states = device
        .supported_performance_states()
        .map_err(|e| format!("Cannot list supported P-states: {e}"))?;
    apply_offsets(device, &states, core, memory)
}

fn apply_offsets(
    device: &mut impl Offsets,
    states: &[PerformanceState],
    core: Option<i32>,
    memory: Option<i32>,
) -> Result<(), String> {
    if !states.contains(&P0) {
        return Err("The driver did not report P0 support".into());
    }

    // Validate and snapshot both domains before the first write.
    let mut changes = Vec::new();
    for (clock, offset) in [(Clock::Graphics, core), (Clock::Memory, memory)] {
        if let Some(target) = offset {
            changes.push(Change::prepare(device, states, clock, target)?);
        }
    }

    for (i, change) in changes.iter().enumerate() {
        if let Err(error) = device.set_p0(change.clock, change.target) {
            return Err(rollback(device, &changes[..i], error));
        }
        if let Err(error) = change.verify(device, change.target) {
            return Err(rollback(device, &changes[..=i], error));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Clock::{Graphics, Memory};

    const STATES: &[PerformanceState] = &[PerformanceState::Eight, P0];

    #[derive(Default)]
    struct Mock {
        writes: Vec<(Clock, i32)>,
        shared_states: bool,
    }

    impl Offsets for Mock {
        fn read(&self, clock: Clock, state: PerformanceState) -> Result<ClockOffset, String> {
            let offset = self
                .writes
                .iter()
                .rev()
                .find(|(domain, _)| *domain == clock);
            Ok(ClockOffset {
                version: 1,
                clock_type: clock,
                state,
                clock_offset_mhz: if state == P0 || self.shared_states {
                    offset.map_or(25, |&(_, value)| value)
                } else {
                    25
                },
                min_clock_offset_mhz: -500,
                max_clock_offset_mhz: 500,
            })
        }

        fn set_p0(&mut self, clock: Clock, offset: i32) -> Result<(), String> {
            self.writes.push((clock, offset));
            if clock == Memory {
                return Err("Memory write failed".into());
            }
            Ok(())
        }
    }

    #[test]
    fn invalid_memory_offset_prevents_any_write() {
        let mut device = Mock::default();
        assert!(apply_offsets(&mut device, STATES, Some(100), Some(501)).is_err());
        assert!(device.writes.is_empty());
    }

    #[test]
    fn failed_memory_write_restores_graphics() {
        let mut device = Mock::default();
        let err = apply_offsets(&mut device, STATES, Some(100), Some(-500)).unwrap_err();
        assert_eq!(err, "Memory write failed");
        assert_eq!(
            device.writes,
            [(Graphics, 100), (Memory, -500), (Graphics, 25)]
        );
    }

    #[test]
    fn driver_changing_lower_states_triggers_rollback() {
        let mut device = Mock {
            shared_states: true,
            ..Mock::default()
        };
        let err = apply_offsets(&mut device, STATES, Some(100), None).unwrap_err();
        assert!(err.contains("P8"));
        assert_eq!(device.writes, [(Graphics, 100), (Graphics, 25)]);
    }
}
