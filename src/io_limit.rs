//! Keeps a long disk job from stalling the machine: a rate cap shared by all threads, and a pause
//! while the whole system is waiting on disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Small operations cost the disk far more than their bytes, so each one counts as at least this.
const MIN_CHARGE: u64 = 64 * 1024;
/// Charge for a directory listing or extent lookup.
const METADATA_CHARGE: u64 = 4 * 1024;
const CHECK_EVERY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct IoLimits {
    /// MiB per second across all threads; 0 is unlimited.
    pub max_mib_per_sec: u64,
    /// Pause at this percentage of time with every task stalled on disk; 0 never pauses.
    pub max_pressure: f64,
    pub time_limit: Option<Duration>,
}

struct State {
    /// When the bytes admitted so far will have been paid for.
    paid_until: Instant,
    checked: Instant,
    paused: Duration,
}

pub struct IoLimiter {
    limits: IoLimits,
    pressure_file: PathBuf,
    deadline: Option<Instant>,
    state: Mutex<State>,
}

impl IoLimiter {
    pub fn new(limits: IoLimits) -> Self {
        Self::with_source(limits, "/proc/pressure/io".into())
    }

    fn with_source(limits: IoLimits, pressure_file: PathBuf) -> Self {
        let now = Instant::now();
        Self {
            deadline: limits.time_limit.map(|d| now + d),
            limits,
            pressure_file,
            state: Mutex::new(State {
                paid_until: now,
                checked: now.checked_sub(CHECK_EVERY).unwrap_or(now),
                paused: Duration::ZERO,
            }),
        }
    }

    pub fn out_of_time(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    pub fn paused(&self) -> Duration {
        self.state.lock().unwrap().paused
    }

    /// Wait until `bytes` more may be read or written. Returns false once the time limit passes.
    pub fn acquire(&self, bytes: u64) -> bool {
        self.wait_and_charge(bytes.max(MIN_CHARGE))
    }

    /// Like `acquire`, for a directory listing or extent lookup.
    pub fn acquire_metadata(&self) -> bool {
        self.wait_and_charge(METADATA_CHARGE)
    }

    fn wait_and_charge(&self, bytes: u64) -> bool {
        // Held while waiting, so one slow disk stops every thread rather than just this one.
        let mut state = self.state.lock().unwrap();
        if state.checked.elapsed() >= CHECK_EVERY {
            // Resume well below the limit, or the job would flap at the threshold.
            let mut threshold = 1.0;
            while self.busy(threshold) {
                threshold = 0.5;
                if self.out_of_time() {
                    return false;
                }
                std::thread::sleep(CHECK_EVERY);
                state.paused += CHECK_EVERY;
            }
            state.checked = Instant::now();
        }
        if self.out_of_time() {
            return false;
        }
        if self.limits.max_mib_per_sec > 0 {
            let now = Instant::now();
            if state.paid_until > now {
                std::thread::sleep(state.paid_until - now);
            }
            let rate = self.limits.max_mib_per_sec as f64 * 1024.0 * 1024.0;
            let cost = Duration::from_secs_f64(bytes as f64 / rate);
            state.paid_until = state.paid_until.max(now) + cost;
        }
        true
    }

    fn busy(&self, scale: f64) -> bool {
        let limit = self.limits.max_pressure;
        limit > 0.0 && io_full_avg10(&self.pressure_file).is_some_and(|p| p >= limit * scale)
    }
}

/// Share of the last 10 seconds, in percent, in which every runnable task was stalled on I/O.
fn io_full_avg10(path: &Path) -> Option<f64> {
    fs::read_to_string(path)
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("full avg10="))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> IoLimits {
        IoLimits {
            max_mib_per_sec: 0,
            max_pressure: 10.0,
            time_limit: None,
        }
    }

    fn quiet(dir: &Path) -> PathBuf {
        write_pressure(dir, 0.0);
        dir.join("io")
    }

    /// Replaced in one step, so a reader never sees an empty file.
    fn write_pressure(dir: &Path, full: f64) {
        let line = |k: &str, v: f64| format!("{k} avg10={v:.2} avg60=0.00 avg300=0.00 total=1\n");
        fs::write(dir.join("new"), line("some", 99.0) + &line("full", full)).unwrap();
        fs::rename(dir.join("new"), dir.join("io")).unwrap();
    }

    #[test]
    fn pauses_while_the_disk_is_stalled_and_resumes_well_below_the_limit() {
        let td = tempfile::tempdir().unwrap();
        let io = quiet(td.path());
        let limiter = IoLimiter::with_source(limits(), io);
        assert!(limiter.acquire(1), "a quiet disk is not held");
        write_pressure(td.path(), 40.0);
        std::thread::sleep(CHECK_EVERY);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| limiter.acquire(1));
            for still_too_high in [40.0, 7.0] {
                write_pressure(td.path(), still_too_high);
                std::thread::sleep(Duration::from_millis(1200));
                assert!(
                    !worker.is_finished(),
                    "should be paused at {still_too_high}%"
                );
            }
            write_pressure(td.path(), 2.0);
            assert!(worker.join().unwrap());
        });
        assert!(limiter.paused() > Duration::ZERO);
    }

    #[test]
    fn caps_the_rate_and_charges_small_operations() {
        let td = tempfile::tempdir().unwrap();
        let io = quiet(td.path());
        let limits = IoLimits {
            max_mib_per_sec: 4,
            ..limits()
        };
        let limiter = IoLimiter::with_source(limits, io);
        let start = Instant::now();
        // 64 tiny operations count as 4 MiB, so the 65th waits for about a second.
        for _ in 0..65 {
            assert!(limiter.acquire(1));
        }
        assert!(
            start.elapsed() >= Duration::from_millis(950),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn time_limit_ends_a_pause() {
        let td = tempfile::tempdir().unwrap();
        let io = quiet(td.path());
        write_pressure(td.path(), 90.0);
        let limits = IoLimits {
            time_limit: Some(Duration::from_millis(600)),
            ..limits()
        };
        assert!(!IoLimiter::with_source(limits, io).acquire(1));
    }
}
