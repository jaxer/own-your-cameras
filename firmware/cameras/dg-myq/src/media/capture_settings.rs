//! Applies picture settings and scene feedback to the active encoder.

use super::chroma::Tuning;
use super::contrast::ContrastCurves;
use super::day_night::LightSample;
use super::exposure::{Exposure, StatisticsSetup};
use super::goke;
use super::sharpness::SharpnessTuning;
use super::video::{SettingError, Video};
use super::white_balance::{Calibration, ColorGains};
use super::{InfraredPosition, SceneObservation, SceneStatistics};
use crate::controls::{
    AntiFlicker, PictureSettings, VideoChange, VideoRequest, VideoSettings, WhiteBalance,
};
use camera_onvif::VideoEncoding;
use std::io;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const CHROMA_RETRY: Duration = Duration::from_secs(1);
const ISP_SETTLE: Duration = Duration::from_millis(120);

#[derive(Default)]
struct IspTuning {
    chroma: Option<Tuning>,
    contrast: Option<ContrastCurves>,
    sharpness: Option<SharpnessTuning>,
    statistics: Option<StatisticsSetup>,
    white_balance: Option<Arc<Calibration>>,
}

impl IspTuning {
    fn load() -> Self {
        if let Err(error) = goke::verify_isp_driver() {
            eprintln!("dg-myq: verify JXH42 ISP: {error}");
            return Self::default();
        }
        let sensor = optional("JXH42 sensor tuning", goke::stock_tuning());
        let application = optional("stock ISP calibration", goke::stock_application());
        let sensor = sensor.as_deref();
        let application = application.as_deref();
        let both = sensor.zip(application);
        Self {
            chroma: sensor
                .and_then(|data| optional("JXH42 color tuning", Tuning::from_tuning(data))),
            contrast: application.and_then(|data| {
                optional(
                    "JXH42 contrast curves",
                    ContrastCurves::from_application(data),
                )
            }),
            sharpness: both.and_then(|(sensor, app)| {
                optional(
                    "JXH42 sharpness tuning",
                    SharpnessTuning::from_stock(sensor, app),
                )
            }),
            statistics: both.and_then(|(sensor, app)| {
                optional(
                    "ISP statistics setup",
                    StatisticsSetup::from_stock(sensor, app),
                )
            }),
            white_balance: sensor
                .and_then(|data| optional("JXH42 white balance", Calibration::from_stock(data)))
                .map(Arc::new),
        }
    }
}

fn optional<T>(name: &str, result: io::Result<T>) -> Option<T> {
    result
        .inspect_err(|error| eprintln!("dg-myq: {name}: {error}"))
        .ok()
}

pub(super) struct CaptureSettings {
    updates: Receiver<VideoRequest>,
    encoding: Option<Arc<RwLock<VideoEncoding>>>,
    infrared: Arc<InfraredPosition>,
    tuning: IspTuning,
    sharpness_level: Option<u8>,
    scene: Arc<SceneStatistics>,
    white_balance_mode: WhiteBalance,
    color_gains: Option<ColorGains>,
    color_sample_after: Instant,
    color_night: Option<bool>,
    exposure: Exposure,
    flicker: AntiFlicker,
    automatic: bool,
    exposure_compensation: u8,
    exposure_sample_after: Instant,
    rejected_gain_step: Option<u8>,
    applied_chroma: Option<bool>,
    failed_chroma: Option<(bool, Instant)>,
}

impl CaptureSettings {
    pub(super) fn new(
        updates: Receiver<VideoRequest>,
        infrared: Arc<InfraredPosition>,
        initial_video: VideoSettings,
    ) -> Self {
        let tuning = IspTuning::load();
        let now = Instant::now();
        Self {
            updates,
            encoding: None,
            infrared,
            tuning,
            sharpness_level: None,
            scene: Arc::new(SceneStatistics::default()),
            white_balance_mode: initial_video.white_balance.unwrap_or(WhiteBalance::Auto),
            color_gains: None,
            color_sample_after: now,
            color_night: None,
            exposure: Exposure::fixed(initial_video.anti_flicker),
            flicker: initial_video.anti_flicker,
            automatic: initial_video.auto_exposure,
            exposure_compensation: initial_video.ae_compensation,
            exposure_sample_after: now,
            rejected_gain_step: None,
            applied_chroma: None,
            failed_chroma: None,
        }
    }

    pub(super) fn restore(
        &mut self,
        video: &Video,
        initial_video: VideoSettings,
    ) -> io::Result<()> {
        if self.tuning.chroma.is_some()
            && let Err(error) = self.apply_picture(video, initial_video.picture)
        {
            eprintln!(
                "dg-myq: restore picture settings: {}",
                io::Error::from(error)
            );
        }
        if self.tuning.contrast.is_some()
            && let Err(error) = self.apply_contrast(video, initial_video.contrast)
        {
            eprintln!("dg-myq: restore contrast: {}", io::Error::from(error));
        }
        if self.tuning.white_balance.is_some()
            && let Some(mode) = initial_video.white_balance
            && let Err(error) = self.apply_white_balance(video, mode)
        {
            eprintln!("dg-myq: restore white balance: {}", io::Error::from(error));
        }
        if self.tuning.sharpness.is_some()
            && let Some(level) = initial_video.sharpness
        {
            match self.apply_sharpness(video, level) {
                Ok(()) => {
                    if let Err(error) = video.request_idr() {
                        eprintln!("dg-myq: request a key frame after restoring sharpness: {error}");
                    }
                }
                Err(SettingError::NotApplied(error)) => {
                    eprintln!("dg-myq: restore sharpness: {error}");
                }
                Err(SettingError::Apply(error)) => return Err(error),
            }
        }
        self.sync_chroma(video);
        Ok(())
    }

    pub(super) fn poll(&mut self, video: &Video) -> io::Result<()> {
        self.sync_chroma(video);
        if let Ok((requested, reply)) = self.updates.try_recv() {
            let result = self.apply_change(video, requested);
            let applied = result.is_ok();
            let uncertain = matches!(&result, Err(SettingError::Apply(_)));
            let _ = reply.send(result.map_err(io::Error::from));
            if uncertain {
                // A failed write can leave the driver and published settings out of sync.
                return Err(io::Error::other(
                    "the driver did not confirm the video setting",
                ));
            }
            if applied && let Err(error) = video.request_idr() {
                eprintln!("dg-myq: request a key frame after a video setting change: {error}");
            }
        }
        if let Some(observation) = self.scene.observation(Instant::now()) {
            if observation.at >= self.exposure_sample_after {
                self.scene.record_light(LightSample {
                    at: observation.at,
                    luma_at_max_exposure: self.exposure.luma_at_max_exposure(observation.luma),
                });
            }
            self.adjust_color(video, observation);
            self.adjust_exposure(video, observation)?;
        }
        Ok(())
    }

    pub(super) fn set_encoding(&mut self, encoding: Option<Arc<RwLock<VideoEncoding>>>) {
        self.encoding = encoding;
    }

    pub(super) fn scene(&self) -> Arc<SceneStatistics> {
        Arc::clone(&self.scene)
    }

    pub(super) fn statistics(&mut self) -> Option<(StatisticsSetup, Option<Arc<Calibration>>)> {
        self.tuning
            .statistics
            .take()
            .map(|setup| (setup, self.tuning.white_balance.clone()))
    }

    fn apply_change(&mut self, video: &Video, change: VideoChange) -> Result<(), SettingError> {
        match change {
            VideoChange::Orientation(orientation) => video
                .set_orientation(orientation)
                .map_err(SettingError::Apply),
            VideoChange::Bitrate(kbps) => {
                video.set_bitrate(kbps)?;
                self.update_encoding(|profile| profile.bitrate_kbps = kbps);
                Ok(())
            }
            VideoChange::Gop(frames) => {
                video.set_gop(frames)?;
                self.update_encoding(|profile| profile.gop = u32::from(frames));
                Ok(())
            }
            VideoChange::Fps(fps) => {
                video.set_fps(fps)?;
                self.update_encoding(|profile| profile.fps = u32::from(fps));
                Ok(())
            }
            VideoChange::AntiFlicker(mode) => {
                let exposure = if self.automatic {
                    self.exposure.with_flicker(mode)
                } else {
                    Exposure::fixed(mode)
                };
                self.apply_exposure(video, exposure)?;
                self.flicker = mode;
                Ok(())
            }
            VideoChange::AutoExposure(enabled) => {
                if enabled && self.scene.luma(Instant::now()).is_none() {
                    return Err(SettingError::NotApplied(io::Error::other(
                        "automatic exposure needs a fresh ISP measurement",
                    )));
                }
                if !enabled {
                    self.apply_exposure(video, Exposure::fixed(self.flicker))?;
                }
                self.automatic = enabled;
                self.rejected_gain_step = None;
                self.exposure_sample_after = self.exposure_sample_after.max(Instant::now());
                Ok(())
            }
            VideoChange::ExposureCompensation(value) => {
                self.exposure_compensation = value;
                self.exposure_sample_after = self.exposure_sample_after.max(Instant::now());
                Ok(())
            }
            VideoChange::WhiteBalance(WhiteBalance::Auto)
                if self.scene.luma(Instant::now()).is_none() =>
            {
                Err(SettingError::NotApplied(io::Error::other(
                    "automatic white balance needs a fresh ISP measurement",
                )))
            }
            VideoChange::WhiteBalance(mode) => self.apply_white_balance(video, mode),
            VideoChange::Picture(picture) => self.apply_picture(video, picture),
            VideoChange::Contrast(level) => self.apply_contrast(video, level),
            VideoChange::Sharpness(level) => self.apply_sharpness(video, level),
        }
    }

    fn apply_white_balance(
        &mut self,
        video: &Video,
        mode: WhiteBalance,
    ) -> Result<(), SettingError> {
        let tuning = self.tuning.white_balance.as_ref().ok_or_else(|| {
            SettingError::NotApplied(io::Error::other(
                "JXH42 white balance tuning is unavailable",
            ))
        })?;
        let gains = match (mode, self.color_gains) {
            (WhiteBalance::Auto, Some(current)) => current,
            _ => tuning.preset(mode),
        };
        video
            .set_white_balance(gains)
            .map_err(SettingError::NotApplied)?;
        self.color_gains = Some(gains);
        self.white_balance_mode = mode;
        self.color_sample_after = Instant::now() + ISP_SETTLE;
        Ok(())
    }

    fn adjust_color(&mut self, video: &Video, sample: SceneObservation) {
        let night = self.infrared.night();
        if self.color_night != night {
            self.color_night = night;
            self.color_sample_after = self.color_sample_after.max(Instant::now() + ISP_SETTLE);
        }
        if self.white_balance_mode != WhiteBalance::Auto
            || night == Some(true)
            || sample.at < self.color_sample_after
        {
            return;
        }
        self.color_sample_after = sample.at + Duration::from_nanos(1);
        if let Some(target) = sample.color {
            let gains = self
                .color_gains
                .map_or(target, |current| current.approach(target));
            if self.color_gains != Some(gains) {
                match video.set_white_balance(gains) {
                    Ok(()) => self.color_gains = Some(gains),
                    Err(error) => {
                        eprintln!("dg-myq: automatic white balance: {error}");
                        self.color_sample_after = Instant::now() + CHROMA_RETRY;
                    }
                }
            }
        }
    }

    fn apply_picture(&self, video: &Video, picture: PictureSettings) -> Result<(), SettingError> {
        let tuning = self.tuning.chroma.as_ref().ok_or_else(|| {
            SettingError::NotApplied(io::Error::other("JXH42 color tuning is unavailable"))
        })?;
        // A rejected matrix request leaves the previous matrix in use.
        video
            .set_color_matrix(&tuning.matrix(picture))
            .map_err(SettingError::NotApplied)
    }

    fn apply_contrast(&self, video: &Video, level: u8) -> Result<(), SettingError> {
        let curves = self.tuning.contrast.as_ref().ok_or_else(|| {
            SettingError::NotApplied(io::Error::other("JXH42 contrast curves are unavailable"))
        })?;
        video
            .set_gamma(&curves.table(level))
            .map_err(SettingError::NotApplied)
    }

    fn apply_sharpness(&mut self, video: &Video, level: u8) -> Result<(), SettingError> {
        let tuning = self.tuning.sharpness.as_ref().ok_or_else(|| {
            SettingError::NotApplied(io::Error::other("JXH42 sharpness tuning is unavailable"))
        })?;
        video.set_sharpness(
            &tuning
                .requests(level, self.exposure.gain_step)
                .map_err(SettingError::NotApplied)?,
        )?;
        self.sharpness_level = Some(level);
        self.rejected_gain_step = None;
        Ok(())
    }

    fn apply_exposure(&mut self, video: &Video, exposure: Exposure) -> Result<(), SettingError> {
        if self.exposure == exposure {
            return Ok(());
        }
        let gain_changed = self.exposure.gain_step != exposure.gain_step;
        let requests = if gain_changed {
            self.tuning
                .sharpness
                .as_ref()
                .zip(self.sharpness_level)
                .map(|(tuning, level)| tuning.requests(level, exposure.gain_step))
                .transpose()
                .map_err(SettingError::NotApplied)?
        } else {
            None
        };
        // Apply decreases first to avoid a bright transient when the shutter
        // and gain change in opposite directions.
        if exposure.shutter < self.exposure.shutter {
            video
                .set_shutter(exposure.shutter)
                .map_err(SettingError::Apply)?;
        }
        if gain_changed {
            video.set_gain(exposure).map_err(SettingError::Apply)?;
        }
        if exposure.shutter > self.exposure.shutter {
            video
                .set_shutter(exposure.shutter)
                .map_err(SettingError::Apply)?;
        }
        if let Some(requests) = requests {
            video
                .set_sharpness(&requests)
                .map_err(|error| SettingError::Apply(error.into()))?;
        }
        self.exposure = exposure;
        self.exposure_sample_after = Instant::now() + ISP_SETTLE;
        Ok(())
    }

    fn adjust_exposure(&mut self, video: &Video, sample: SceneObservation) -> io::Result<()> {
        if !self.automatic || sample.at < self.exposure_sample_after {
            return Ok(());
        }
        self.exposure_sample_after = sample.at + Duration::from_nanos(1);
        let exposure = self
            .exposure
            .adjust(sample.luma, self.exposure_compensation, self.flicker);
        if self.rejected_gain_step != Some(exposure.gain_step) {
            match self.apply_exposure(video, exposure) {
                Ok(()) => {}
                Err(SettingError::NotApplied(error)) => {
                    eprintln!("dg-myq: automatic exposure held at the previous gain: {error}");
                    self.rejected_gain_step = Some(exposure.gain_step);
                }
                Err(SettingError::Apply(error)) => return Err(error),
            }
        }
        Ok(())
    }

    fn update_encoding(&self, update: impl FnOnce(&mut VideoEncoding)) {
        if let Some(encoding) = &self.encoding {
            let mut profile = encoding.write().unwrap_or_else(|error| error.into_inner());
            update(&mut profile);
        }
    }

    fn sync_chroma(&mut self, video: &Video) {
        let (Some(tuning), Some(night)) = (&self.tuning.chroma, self.infrared.night()) else {
            return;
        };
        if self.applied_chroma == Some(night)
            || self
                .failed_chroma
                .is_some_and(|(previous, retry)| previous == night && Instant::now() < retry)
        {
            return;
        }
        match video.set_chroma(&tuning.chroma(night)) {
            Ok(()) => {
                self.applied_chroma = Some(night);
                self.failed_chroma = None;
            }
            Err(error) => {
                self.applied_chroma = None;
                if self
                    .failed_chroma
                    .is_none_or(|(previous, _)| previous != night)
                {
                    eprintln!("dg-myq: apply IR chroma table: {error}");
                }
                self.failed_chroma = Some((night, Instant::now() + CHROMA_RETRY));
            }
        }
    }
}
