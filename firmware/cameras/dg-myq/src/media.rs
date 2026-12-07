//! Control interface for the stock Goke encoder driver.
use crate::controls::VideoRequest;
use std::{
    io,
    sync::{Arc, Mutex, mpsc::SyncSender},
    time::{Duration, Instant},
};

pub(crate) struct VideoControls {
    pub updates: SyncSender<VideoRequest>,
    pub scene: Arc<SceneStatistics>,
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    pub infrared: std::sync::Arc<InfraredPosition>,
}

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
fn retry_video_startup<T>(
    snapshots: bool,
    stopped: impl Fn() -> bool,
    mut start: impl FnMut(bool) -> io::Result<T>,
) -> io::Result<T> {
    match start(snapshots) {
        Err(error) if error.kind() == io::ErrorKind::TimedOut && !stopped() => {
            eprintln!("dg-myq: {error}. Reopening the encoder with one source");
            start(false)
        }
        result => result,
    }
}

#[derive(Default)]
pub(crate) struct SceneStatistics {
    observation: Mutex<Option<SceneObservation>>,
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    light: Mutex<Option<day_night::LightSample>>,
}

#[derive(Clone, Copy)]
struct SceneObservation {
    luma: u32,
    at: Instant,
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    color: Option<white_balance::ColorGains>,
}

impl SceneStatistics {
    #[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
    fn record(&self, observation: SceneObservation) {
        if let Ok(mut sample) = self.observation.lock() {
            *sample = Some(observation);
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    fn clear(&self) {
        if let Ok(mut sample) = self.observation.lock() {
            *sample = None;
        }
        if let Ok(mut sample) = self.light.lock() {
            *sample = None;
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    fn record_light(&self, light: day_night::LightSample) {
        if let Ok(mut sample) = self.light.lock() {
            *sample = Some(light);
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    pub(crate) fn light(&self, now: Instant) -> Option<day_night::LightSample> {
        let sample = (*self.light.lock().ok()?)?;
        (now.saturating_duration_since(sample.at) < Duration::from_secs(2)).then_some(sample)
    }

    pub fn luma(&self, now: Instant) -> Option<u32> {
        self.observation(now).map(|observation| observation.luma)
    }

    fn observation(&self, now: Instant) -> Option<SceneObservation> {
        let observation = (*self.observation.lock().ok()?)?;
        (now.saturating_duration_since(observation.at) < Duration::from_secs(2))
            .then_some(observation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_luma_keeps_real_zero_and_expires_an_old_measurement() {
        let scene = SceneStatistics::default();
        let now = Instant::now();
        assert_eq!(scene.luma(now), None);
        scene.record(SceneObservation {
            luma: 0,
            at: now,
            #[cfg(all(target_os = "linux", target_arch = "arm"))]
            color: None,
        });
        assert_eq!(scene.luma(now + Duration::from_secs(1)), Some(0));
        assert_eq!(scene.luma(now + Duration::from_secs(2)), None);
    }

    #[test]
    fn a_startup_timeout_reopens_video_once_until_cancelled() {
        for (error, stop, expected) in [
            (io::ErrorKind::TimedOut, false, &[true, false][..]),
            (io::ErrorKind::TimedOut, true, &[true][..]),
            (io::ErrorKind::PermissionDenied, false, &[true][..]),
        ] {
            let mut attempts = Vec::new();
            let result = retry_video_startup(
                true,
                || stop,
                |snapshots| {
                    attempts.push(snapshots);
                    Err::<(), _>(error.into())
                },
            );
            assert_eq!(attempts, expected);
            assert_eq!(result.unwrap_err().kind(), error);
        }
    }
}

pub(crate) type Auxiliary = Box<dyn FnOnce(VideoControls) -> io::Result<()> + Send>;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
mod audio;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
mod infrared;

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod day_night;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub(crate) use infrared::{InfraredController, InfraredPosition, IrMode};

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod chroma;

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod contrast;

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod exposure;

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod sharpness;

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod white_balance;

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod encoder;

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod speaker;

#[cfg(any(all(target_os = "linux", target_arch = "arm"), test))]
mod descriptor;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
mod video;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
mod capture_settings;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
mod streaming;

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
mod onvif;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
mod goke;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub use audio::check_audio;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub use goke::{load_dsp, print_state};

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub use infrared::ambient_light;

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub fn ambient_light() -> io::Result<u16> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "ambient light requires the camera's ARM Linux ADC driver",
    ))
}

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub use video::{check_exposure, check_video};

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub use streaming::{install_stop_handlers, serve_media};

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub fn install_stop_handlers() -> io::Result<()> {
    Ok(())
}

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub fn serve_media(
    _: std::sync::Arc<crate::controls::AudioLevels>,
    _: crate::controls::VideoSettings,
    _: i32,
    _: Option<Auxiliary>,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Goke streaming requires the camera's ARM Linux driver",
    ))
}

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub fn check_video() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Goke video check requires the camera's ARM Linux driver",
    ))
}

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub fn check_exposure() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "exposure check requires the camera's ARM Linux ISP driver",
    ))
}

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub fn check_audio() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Goke audio check requires the camera's ARM Linux driver",
    ))
}

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub fn print_state() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Goke media status requires the camera's ARM Linux driver",
    ))
}

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub fn load_dsp() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Goke DSP loading requires the camera's ARM Linux driver",
    ))
}
