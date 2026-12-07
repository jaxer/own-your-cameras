use super::{Luma, RGB_BYTES, awb_tiles};
use crate::STOP;
use crate::media::white_balance::Calibration;
use crate::media::{SceneObservation, SceneStatistics};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

const GET_STATISTICS: u32 = 0x8004_7001;
const CFA_BYTES: usize = 2048;
const AUX_BYTES: usize = 17280;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const INTERRUPT_INTERVAL_NS: libc::c_long = 500_000_000;
// Linux's timer notification type for a single kernel thread.
const SIGEV_THREAD_ID: libc::c_int = 4;
const STATISTICS_SIGNAL: libc::c_int = libc::SIGUSR1;

pub(in crate::media) struct Statistics {
    cfa: Vec<u8>,
    rgb: Vec<u8>,
    aux: Vec<u8>,
}

impl Statistics {
    pub fn new() -> Self {
        Self {
            cfa: vec![0; CFA_BYTES],
            rgb: vec![0; 2 * RGB_BYTES],
            aux: vec![0; AUX_BYTES],
        }
    }

    pub fn read(&mut self, device: &File) -> io::Result<Option<Luma>> {
        let mut flags = [0u8; 3];
        let statuses = flags.as_mut_ptr();
        // The driver clears the status bytes before sleeping and copies a
        // single-exposure result into the first RGB slot.
        let pointers = [
            statuses,
            statuses.wrapping_add(1),
            statuses.wrapping_add(2),
            self.cfa.as_mut_ptr(),
            self.rgb.as_mut_ptr(),
            self.aux.as_mut_ptr(),
        ];
        const _: () = assert!(size_of::<[*mut u8; 6]>() == 24);
        // SAFETY: All six pointers outlive the ioctl and match the pinned driver's output lengths.
        let result =
            unsafe { libc::ioctl(device.as_raw_fd(), GET_STATISTICS as _, pointers.as_ptr()) };
        if result < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(None)
            } else {
                Err(error)
            };
        }
        (flags[1] == 1)
            .then(|| Luma::from_rgb(&self.rgb[..RGB_BYTES]))
            .transpose()
    }
}

extern "C" fn interrupt_wait(_: libc::c_int) {}

struct InterruptTimer(libc::timer_t);

impl InterruptTimer {
    fn start() -> io::Result<Self> {
        // A periodic signal covers arrival just before the interruptible ioctl.
        // SAFETY: The Linux records are initialized before use, and notification
        // targets only this thread with a C handler that returns immediately.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = interrupt_wait as *const () as libc::sighandler_t;
            libc::sigemptyset(&raw mut action.sa_mask);
            if libc::sigaction(STATISTICS_SIGNAL, &raw const action, std::ptr::null_mut()) < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut signals: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut signals);
            libc::sigaddset(&raw mut signals, STATISTICS_SIGNAL);
            let error =
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const signals, std::ptr::null_mut());
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            let mut notification: libc::sigevent = std::mem::zeroed();
            notification.sigev_notify = SIGEV_THREAD_ID;
            notification.sigev_notify_thread_id = libc::syscall(libc::SYS_gettid) as libc::pid_t;
            notification.sigev_signo = STATISTICS_SIGNAL;
            let mut timer = std::ptr::null_mut();
            if libc::timer_create(libc::CLOCK_MONOTONIC, &raw mut notification, &raw mut timer) < 0
            {
                return Err(io::Error::last_os_error());
            }
            let timer = Self(timer);
            let period = libc::timespec {
                tv_sec: 0,
                tv_nsec: INTERRUPT_INTERVAL_NS,
            };
            let frequency = libc::itimerspec {
                it_value: period,
                it_interval: period,
            };
            if libc::timer_settime(timer.0, 0, &raw const frequency, std::ptr::null_mut()) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(timer)
        }
    }
}

impl Drop for InterruptTimer {
    fn drop(&mut self) {
        // SAFETY: This guard exclusively owns the successfully created timer.
        unsafe { libc::timer_delete(self.0) };
    }
}

pub(in crate::media) fn monitor(
    device: File,
    scene: Arc<SceneStatistics>,
    white_balance: Option<Arc<Calibration>>,
) -> io::Result<()> {
    let _timer = InterruptTimer::start()?;
    let mut statistics = Statistics::new();
    let result = (|| {
        while !STOP.load(Ordering::Relaxed) {
            let requested_at = Instant::now();
            if let Some(luma) = statistics.read(&device)? {
                let color = white_balance.as_ref().and_then(|calibration| {
                    calibration.estimate(awb_tiles(&statistics.rgb[..RGB_BYTES])?)
                });
                scene.record(SceneObservation {
                    luma: luma.mean,
                    at: requested_at,
                    color,
                });
            }
            thread::sleep(SAMPLE_INTERVAL);
        }
        Ok(())
    })();
    scene.clear();
    result
}
