//! The capture schedule that the KVM asks for with video.schedule: one frame
//! in each refresh of the viewer's screen, at the time in the refresh that
//! gets it to the screen soonest.

use crate::protocol::VideoSchedule;
use std::time::{Duration, Instant};

/// One time to capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub at: Instant,
    /// How long the capture may wait for a new picture, from `at` or, when
    /// that has passed, from now. A later one belongs to the next slot: it
    /// would be with the viewer no sooner.
    pub window: Duration,
}

/// The slots, `period` apart. Off until the KVM sends a period.
#[derive(Debug, Default)]
pub struct Schedule {
    grid: Option<Grid>,
}

#[derive(Debug)]
struct Grid {
    period: Duration,
    next: Instant,
}

impl Schedule {
    pub fn set(&mut self, wanted: VideoSchedule, now: Instant) {
        let period = Duration::from_micros(wanted.period_us.into());
        if period.is_zero() {
            self.grid = None;
            return;
        }
        let next = self.grid.as_ref().map_or(now + period, |grid| grid.next);
        let shift = Duration::from_micros(wanted.shift_us.unsigned_abs().into());
        let next = if wanted.shift_us < 0 {
            next.checked_sub(shift).unwrap_or(next)
        } else {
            next + shift
        };
        self.grid = Some(Grid { period, next });
    }

    /// Takes the next slot. A slot that is less than half a period old is
    /// still good, so a pass that ran a little long loses no frame.
    pub fn take(&mut self, now: Instant) -> Option<Slot> {
        let grid = self.grid.as_mut()?;
        if let Some(late) = now.checked_duration_since(grid.next + grid.period / 2) {
            let missed = late.as_nanos() / grid.period.as_nanos() + 1;
            grid.next += grid.period * u32::try_from(missed).unwrap_or(u32::MAX);
        }
        let at = grid.next;
        grid.next += grid.period;
        let end = at + grid.period / 4;
        Some(Slot {
            at,
            window: end.saturating_duration_since(at.max(now)),
        })
    }

    /// Sleeps until the next slot, and gives the time that the capture may
    /// then wait for a new picture. None without a schedule.
    #[cfg(not(target_os = "linux"))]
    pub fn wait(&mut self) -> Option<Duration> {
        let slot = self.take(Instant::now())?;
        std::thread::sleep(slot.at.saturating_duration_since(Instant::now()));
        Some(slot.window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: Duration = Duration::from_micros(10_000);

    fn schedule(start: Instant) -> Schedule {
        let mut schedule = Schedule::default();
        schedule.set(wanted(0), start);
        schedule
    }

    fn wanted(shift_us: i32) -> VideoSchedule {
        VideoSchedule {
            period_us: 10_000,
            shift_us,
        }
    }

    #[test]
    fn slots_are_one_period_apart_until_the_schedule_ends() {
        let start = Instant::now();
        let mut schedule = schedule(start);
        for n in 1..5 {
            let slot = schedule.take(start + PERIOD * (n - 1)).unwrap();
            assert_eq!(slot.at, start + PERIOD * n);
        }
        schedule.set(
            VideoSchedule {
                period_us: 0,
                shift_us: 0,
            },
            start,
        );
        assert_eq!(schedule.take(start), None);
    }

    #[test]
    fn a_shift_moves_every_later_slot() {
        let start = Instant::now();
        let mut schedule = schedule(start);
        schedule.set(wanted(-3_000), start);
        assert_eq!(
            schedule.take(start).unwrap().at,
            start + Duration::from_micros(7_000)
        );
        // A shift by one period leaves out one frame.
        schedule.set(wanted(10_000), start);
        assert_eq!(
            schedule.take(start).unwrap().at,
            start + Duration::from_micros(27_000)
        );
    }

    #[test]
    fn a_late_pass_takes_the_slot_it_missed_by_less_than_half_a_period() {
        let start = Instant::now();
        let mut first = schedule(start);
        let slot = first.take(start + PERIOD + PERIOD / 5).unwrap();
        assert_eq!(slot.at, start + PERIOD);
        assert_eq!(slot.window, PERIOD / 4 - PERIOD / 5);
        let mut later = schedule(start);
        let slot = later.take(start + PERIOD + PERIOD / 3).unwrap();
        assert_eq!(slot.at, start + PERIOD);
        assert_eq!(slot.window, Duration::ZERO);
        let mut second = schedule(start);
        let slot = second.take(start + PERIOD * 4 + PERIOD * 3 / 4).unwrap();
        assert_eq!(slot.at, start + PERIOD * 5);
        assert_eq!(slot.window, PERIOD / 4);
    }
}
