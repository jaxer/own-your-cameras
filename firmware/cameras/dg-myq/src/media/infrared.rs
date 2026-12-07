//! Filter selector and IR illumination on the T821-B0 board.
use super::{ambient_light, day_night::LightWindow};
use crate::STOP;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const GPIO: &str = "/sys/class/gpio";
const STATE: &str = "/tmp/oyc-infrared";
const LIGHT_SAMPLE_INTERVAL: Duration = Duration::from_millis(10);
const LIGHT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const OUTPUT_RETRY_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct InfraredPosition(AtomicU8);

impl InfraredPosition {
    pub(crate) fn update(&self, night: Option<bool>) {
        let value = night.map_or(0, |night| 1 + u8::from(night));
        self.0.store(value, Ordering::Relaxed);
    }

    pub(super) fn night(&self) -> Option<bool> {
        match self.0.load(Ordering::Relaxed) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }
}

fn lock_outputs() -> io::Result<File> {
    let path = Path::new(STATE);
    if let Err(error) = DirBuilder::new().mode(0o700).create(path)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "expected a private root-owned IR directory",
        ));
    }
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path.join("lock"))?;
    // SAFETY: lock owns this descriptor throughout the lock request.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(lock)
}

struct Output {
    number: &'static str,
    path: PathBuf,
    claim: PathBuf,
}

impl Output {
    fn open(number: &'static str, high: bool) -> io::Result<Self> {
        let path = PathBuf::from(format!("{GPIO}/gpio{number}"));
        let claim = PathBuf::from(STATE).join(number);
        // Sysfs exports outlive their process. Reuse only a recorded claim
        // from this boot while holding the exclusive process lock.
        let recorded = claim.try_exists()?;
        let recovering = recorded && path.try_exists()?;
        if !recovering {
            if recorded {
                fs::remove_file(&claim)?;
            }
            fs::write(format!("{GPIO}/export"), number)?;
        }
        let output = Self {
            number,
            path,
            claim,
        };
        if !recovering {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&output.claim)?;
        }
        // Select the initial level and output direction in one operation.
        fs::write(
            output.path.join("direction"),
            if high { "high" } else { "low" },
        )?;
        Ok(output)
    }

    fn set(&self, high: bool) -> io::Result<()> {
        fs::write(self.path.join("value"), if high { "1" } else { "0" })
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if fs::write(format!("{GPIO}/unexport"), self.number).is_ok()
            || matches!(self.path.try_exists(), Ok(false))
        {
            let _ = fs::remove_file(&self.claim);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IrMode {
    Day,
    Night,
    Auto,
}

impl IrMode {
    pub fn from_setting(value: i32) -> Self {
        match value {
            1 => Self::Night,
            2 => Self::Auto,
            _ => Self::Day,
        }
    }
}

struct AutoLight {
    window: LightWindow,
    next: Instant,
}

struct Infrared {
    lamp: Output,
    filter: Output,
    night: bool,
    automatic: Option<AutoLight>,
    _lock: File,
}

impl Infrared {
    fn open(mode: IrMode, now: Instant) -> io::Result<Self> {
        let lock = lock_outputs()?;
        // Start with illumination off while selecting the filter position.
        let night = mode == IrMode::Night;
        let lamp = Output::open("46", false)?;
        let filter = Output::open("40", night)?;
        let infrared = Self {
            lamp,
            filter,
            night,
            automatic: (mode == IrMode::Auto).then(|| AutoLight {
                window: LightWindow::new(),
                next: now,
            }),
            _lock: lock,
        };
        infrared.lamp.set(night)?;
        Ok(infrared)
    }

    fn set(&mut self, night: bool) -> io::Result<()> {
        if night {
            self.filter.set(true)?;
            self.lamp.set(true)?;
        } else {
            self.lamp.set(false)?;
            self.filter.set(false)?;
        }
        self.night = night;
        Ok(())
    }

    fn set_mode(&mut self, mode: IrMode, now: Instant) -> io::Result<()> {
        if mode == IrMode::Auto {
            self.automatic.get_or_insert_with(|| AutoLight {
                window: LightWindow::new(),
                next: now,
            });
        } else {
            self.set(mode == IrMode::Night)?;
            self.automatic = None;
        }
        Ok(())
    }

    fn poll_in(&self, now: Instant, cap: Duration) -> Duration {
        self.automatic.as_ref().map_or(cap, |light| {
            light.next.saturating_duration_since(now).min(cap)
        })
    }

    fn poll(&mut self, now: Instant) -> io::Result<()> {
        let Some(light) = &mut self.automatic else {
            return Ok(());
        };
        if now < light.next {
            return Ok(());
        }
        let sample = match ambient_light() {
            Ok(value) if value < 1024 => value,
            _ => {
                // Keep the last applied position while fresh readings are unavailable.
                light.window = LightWindow::new();
                light.next = now + LIGHT_RETRY_INTERVAL;
                return Ok(());
            }
        };
        light.next = now + LIGHT_SAMPLE_INTERVAL;
        let night = light.window.sample(sample, self.night);
        if night != self.night {
            self.set(night)?;
        }
        Ok(())
    }
}

impl Drop for Infrared {
    fn drop(&mut self) {
        let _ = self.lamp.set(false);
    }
}

pub(crate) struct InfraredController {
    outputs: Option<Infrared>,
    mode: IrMode,
    retry_at: Instant,
}

impl InfraredController {
    pub fn start(mode: IrMode, now: Instant) -> Self {
        let outputs = Infrared::open(mode, now)
            .inspect_err(|error| eprintln!("dg-myq: IR filter and light: {error}"))
            .ok();
        Self {
            outputs,
            mode,
            retry_at: now + OUTPUT_RETRY_INTERVAL,
        }
    }

    pub fn night(&self) -> Option<bool> {
        self.outputs.as_ref().map(|outputs| outputs.night)
    }

    pub fn set_mode(&mut self, mode: IrMode, now: Instant) -> io::Result<()> {
        let result = match &mut self.outputs {
            Some(outputs) => outputs.set_mode(mode, now),
            None => Infrared::open(mode, now).map(|outputs| self.outputs = Some(outputs)),
        };
        if result.is_ok() {
            self.mode = mode;
        } else {
            self.release(now);
        }
        result
    }

    pub fn poll_in(&self, now: Instant, cap: Duration) -> Duration {
        self.outputs
            .as_ref()
            .map_or(cap, |outputs| outputs.poll_in(now, cap))
    }

    /// Returns true when the controller has recovered ownership of the outputs.
    pub fn poll(&mut self, now: Instant) -> io::Result<bool> {
        if let Some(outputs) = &mut self.outputs {
            if let Err(error) = outputs.poll(now) {
                self.release(now);
                return Err(error);
            }
        } else if now >= self.retry_at {
            self.retry_at = now + OUTPUT_RETRY_INTERVAL;
            self.outputs = Infrared::open(self.mode, now).ok();
            return Ok(self.outputs.is_some());
        }
        Ok(false)
    }

    fn release(&mut self, now: Instant) {
        self.outputs = None;
        self.retry_at = now + OUTPUT_RETRY_INTERVAL;
    }
}

pub(super) fn run_lighting(mode: IrMode, position: &InfraredPosition) {
    if STOP.load(Ordering::Relaxed) {
        return;
    }
    let mut controller = InfraredController::start(mode, Instant::now());
    while !STOP.load(Ordering::Relaxed) {
        if let Err(error) = controller.poll(Instant::now()) {
            eprintln!("dg-myq: IR filter and light: {error}");
        }
        position.update(controller.night());
        thread::sleep(controller.poll_in(Instant::now(), Duration::from_millis(100)));
    }
    position.update(None);
}
