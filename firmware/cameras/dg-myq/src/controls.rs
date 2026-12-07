//! Live camera settings and their stored values.
use camera_transport::settings::{FileDisk, JsonCodec, Spec, Values};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel};

const MICROPHONE: u16 = 1;
const SPEAKER: u16 = 2;
const MIRROR: u16 = 3;
const FLIP: u16 = 4;
pub(crate) const IR_MODE: u16 = 5;
const MAIN_BITRATE: u16 = 6;
const MAIN_GOP: u16 = 7;
const BRIGHTNESS: u16 = 8;
const SATURATION: u16 = 9;
const CONTRAST: u16 = 10;
const MAIN_FPS: u16 = 11;
const HUE: u16 = 12;
const ANTI_FLICKER: u16 = 13;
const SHARPNESS: u16 = 14;
const AUTO_EXPOSURE: u16 = 15;
const AE_COMPENSATION: u16 = 16;
const WHITE_BALANCE: u16 = 17;
pub(crate) const SENSOR_FPS: u8 = 25;
const DEFAULT_BITRATE: i32 = 1200;
const DEFAULT_GOP: i32 = 50;
const DEFAULT_BRIGHTNESS: i32 = 128;
const DEFAULT_SATURATION: i32 = 64;
const DEFAULT_CONTRAST: i32 = 128;
const DEFAULT_SHARPNESS: i32 = 128;
const DEFAULT_HUE: i32 = 128;
const DEFAULT_AE_COMPENSATION: i32 = 128;

pub(crate) const SPECS: &[Spec] = &[
    Spec::number(
        MICROPHONE,
        "mic_volume",
        "Mic volume",
        (0, 100),
        Some("%"),
        100,
    ),
    Spec::number(
        SPEAKER,
        "speaker_volume",
        "Speaker volume",
        (0, 100),
        Some("%"),
        25,
    ),
    Spec::switch(MIRROR, "mirror", "Mirror", false),
    Spec::switch(FLIP, "flip", "Flip", false),
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    Spec::select(
        IR_MODE,
        "ir_mode",
        "IR filter and light",
        &["day", "night", "auto"],
        0,
    ),
    Spec::number(
        MAIN_BITRATE,
        "main_bitrate",
        "Main maximum bitrate",
        (256, 2000),
        Some("kbit/s"),
        DEFAULT_BITRATE,
    ),
    Spec::number(
        MAIN_GOP,
        "main_gop",
        "Main keyframe interval",
        (1, 256),
        Some("frames"),
        DEFAULT_GOP,
    ),
    Spec::number(
        BRIGHTNESS,
        "brightness",
        "Brightness",
        (0, 255),
        None,
        DEFAULT_BRIGHTNESS,
    ),
    Spec::number(
        SATURATION,
        "saturation",
        "Saturation",
        (0, 127),
        None,
        DEFAULT_SATURATION,
    ),
    Spec::number(
        CONTRAST,
        "contrast",
        "Contrast",
        (0, 255),
        None,
        DEFAULT_CONTRAST,
    ),
    Spec::number(
        SHARPNESS,
        "sharpness",
        "Sharpness",
        (0, 255),
        None,
        DEFAULT_SHARPNESS,
    ),
    Spec::number(HUE, "hue", "Hue", (0, 255), None, DEFAULT_HUE),
    Spec::select(
        ANTI_FLICKER,
        "anti_flicker",
        "Anti-flicker",
        &["off", "50hz", "60hz"],
        0,
    ),
    Spec::switch(AUTO_EXPOSURE, "auto_exposure", "Automatic exposure", false),
    Spec::number(
        AE_COMPENSATION,
        "ae_compensation",
        "Exposure compensation",
        (0, 255),
        None,
        DEFAULT_AE_COMPENSATION,
    ),
    Spec::select(
        WHITE_BALANCE,
        "white_balance",
        "White balance",
        &[
            "auto",
            "daylight",
            "cloudy",
            "incandescent",
            "fluorescent",
            "fluorescent_high",
            "daylight_4000k",
            "daylight_5000k",
        ],
        0,
    ),
    Spec::number(
        MAIN_FPS,
        "main_fps_target",
        "Main target FPS",
        (1, SENSOR_FPS as i32),
        Some("fps"),
        SENSOR_FPS as i32,
    ),
];

pub(crate) type Settings = Values<'static, FileDisk, JsonCodec>;

pub(crate) struct AudioLevels {
    microphone: AtomicI32,
    speaker: AtomicI32,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Orientation {
    mirror: bool,
    flip: bool,
}

impl Orientation {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            mirror: settings.get(MIRROR) == Some(1),
            flip: settings.get(FLIP) == Some(1),
        }
    }

    pub fn updated(mut self, slot: u16, value: i32) -> Option<Self> {
        match slot {
            MIRROR => self.mirror = value == 1,
            FLIP => self.flip = value == 1,
            _ => return None,
        }
        Some(self)
    }

    #[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
    pub fn driver_mode(self) -> u32 {
        match (self.mirror, self.flip) {
            (false, false) => 3,
            (true, false) => 1,
            (false, true) => 2,
            (true, true) => 0,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PictureSettings {
    pub brightness: u8,
    pub saturation: u8,
    pub hue: u8,
}

impl Default for PictureSettings {
    fn default() -> Self {
        Self {
            brightness: DEFAULT_BRIGHTNESS as u8,
            saturation: DEFAULT_SATURATION as u8,
            hue: DEFAULT_HUE as u8,
        }
    }
}

impl PictureSettings {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            brightness: settings.get(BRIGHTNESS).unwrap_or(DEFAULT_BRIGHTNESS) as u8,
            saturation: settings.get(SATURATION).unwrap_or(DEFAULT_SATURATION) as u8,
            hue: settings.get(HUE).unwrap_or(DEFAULT_HUE) as u8,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum AntiFlicker {
    #[default]
    Off,
    Hz50,
    Hz60,
}

impl AntiFlicker {
    fn from_setting(value: i32) -> Self {
        match value {
            1 => Self::Hz50,
            2 => Self::Hz60,
            _ => Self::Off,
        }
    }

    #[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
    pub fn shutter_ticks(self) -> u32 {
        const TICKS_PER_SECOND: u32 = 512_000_000;
        let divisor = match self {
            Self::Off => 60,
            Self::Hz50 => 50,
            Self::Hz60 => 40,
        };
        // The presets span two 100 Hz or three 120 Hz light cycles.
        (TICKS_PER_SECOND + divisor / 2) / divisor
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhiteBalance {
    Auto,
    Daylight,
    Cloudy,
    Incandescent,
    Fluorescent,
    FluorescentHigh,
    Daylight4000,
    Daylight5000,
}

impl WhiteBalance {
    fn from_setting(value: i32) -> Self {
        match value {
            1 => Self::Daylight,
            2 => Self::Cloudy,
            3 => Self::Incandescent,
            4 => Self::Fluorescent,
            5 => Self::FluorescentHigh,
            6 => Self::Daylight4000,
            7 => Self::Daylight5000,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy)]
#[cfg_attr(not(all(target_os = "linux", target_arch = "arm")), allow(dead_code))]
pub(crate) struct VideoSettings {
    pub orientation: Orientation,
    pub bitrate_kbps: u32,
    pub gop: u16,
    pub fps: u8,
    pub anti_flicker: AntiFlicker,
    pub auto_exposure: bool,
    pub ae_compensation: u8,
    pub white_balance: Option<WhiteBalance>,
    pub picture: PictureSettings,
    pub contrast: u8,
    pub sharpness: Option<u8>,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            orientation: Orientation::default(),
            bitrate_kbps: DEFAULT_BITRATE as u32,
            gop: DEFAULT_GOP as u16,
            fps: SENSOR_FPS,
            anti_flicker: AntiFlicker::Off,
            auto_exposure: false,
            ae_compensation: DEFAULT_AE_COMPENSATION as u8,
            white_balance: None,
            picture: PictureSettings::default(),
            contrast: DEFAULT_CONTRAST as u8,
            sharpness: None,
        }
    }
}

impl VideoSettings {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            orientation: Orientation::from_settings(settings),
            bitrate_kbps: settings.get(MAIN_BITRATE).unwrap_or(DEFAULT_BITRATE) as u32,
            gop: settings.get(MAIN_GOP).unwrap_or(DEFAULT_GOP) as u16,
            fps: settings.get(MAIN_FPS).unwrap_or(i32::from(SENSOR_FPS)) as u8,
            anti_flicker: AntiFlicker::from_setting(settings.get(ANTI_FLICKER).unwrap_or_default()),
            auto_exposure: settings.get(AUTO_EXPOSURE) == Some(1),
            ae_compensation: settings
                .get(AE_COMPENSATION)
                .unwrap_or(DEFAULT_AE_COMPENSATION) as u8,
            white_balance: settings.is_set(WHITE_BALANCE).then(|| {
                WhiteBalance::from_setting(settings.get(WHITE_BALANCE).unwrap_or_default())
            }),
            picture: PictureSettings::from_settings(settings),
            contrast: settings.get(CONTRAST).unwrap_or(DEFAULT_CONTRAST) as u8,
            sharpness: settings
                .is_set(SHARPNESS)
                .then(|| settings.get(SHARPNESS).unwrap_or(DEFAULT_SHARPNESS) as u8),
        }
    }
}

#[cfg_attr(not(all(target_os = "linux", target_arch = "arm")), allow(dead_code))]
pub(crate) enum VideoChange {
    Orientation(Orientation),
    Bitrate(u32),
    Gop(u16),
    Fps(u8),
    AntiFlicker(AntiFlicker),
    AutoExposure(bool),
    ExposureCompensation(u8),
    WhiteBalance(WhiteBalance),
    Picture(PictureSettings),
    Contrast(u8),
    Sharpness(u8),
}

impl VideoChange {
    pub fn is_slot(slot: u16) -> bool {
        matches!(
            slot,
            MIRROR
                | FLIP
                | MAIN_BITRATE
                | MAIN_GOP
                | MAIN_FPS
                | ANTI_FLICKER
                | AUTO_EXPOSURE
                | AE_COMPENSATION
                | WHITE_BALANCE
                | BRIGHTNESS
                | SATURATION
                | CONTRAST
                | SHARPNESS
                | HUE
        )
    }

    pub fn is_picture(slot: u16) -> bool {
        matches!(
            slot,
            BRIGHTNESS | SATURATION | CONTRAST | SHARPNESS | HUE | WHITE_BALANCE
        )
    }

    pub fn from_setting(settings: &Settings, slot: u16, value: i32) -> Self {
        match slot {
            MAIN_BITRATE => Self::Bitrate(value as u32),
            MAIN_GOP => Self::Gop(value as u16),
            MAIN_FPS => Self::Fps(value as u8),
            ANTI_FLICKER => Self::AntiFlicker(AntiFlicker::from_setting(value)),
            AUTO_EXPOSURE => Self::AutoExposure(value == 1),
            AE_COMPENSATION => Self::ExposureCompensation(value as u8),
            WHITE_BALANCE => Self::WhiteBalance(WhiteBalance::from_setting(value)),
            CONTRAST => Self::Contrast(value as u8),
            SHARPNESS => Self::Sharpness(value as u8),
            BRIGHTNESS | SATURATION | HUE => {
                let mut picture = PictureSettings::from_settings(settings);
                match slot {
                    BRIGHTNESS => picture.brightness = value as u8,
                    SATURATION => picture.saturation = value as u8,
                    _ => picture.hue = value as u8,
                }
                Self::Picture(picture)
            }
            _ => Self::Orientation(
                Orientation::from_settings(settings)
                    .updated(slot, value)
                    .expect("queued video setting"),
            ),
        }
    }
}

pub(crate) type VideoRequest = (VideoChange, Sender<io::Result<()>>);

pub(crate) fn request_video_change(
    worker: Option<&SyncSender<VideoRequest>>,
    change: VideoChange,
) -> io::Result<Receiver<io::Result<()>>> {
    let (reply, result) = channel();
    worker
        .ok_or_else(video_unavailable)?
        .try_send((change, reply))
        .map_err(|_| video_unavailable())?;
    Ok(result)
}

pub(crate) fn video_unavailable() -> io::Error {
    io::Error::other("video capture is unavailable")
}

pub(crate) fn load() -> (Settings, Arc<AudioLevels>) {
    let (settings, problems) = Values::load(
        SPECS,
        FileDisk::new("/rom/oyc/settings.json").private_dir(),
        JsonCodec,
    );
    for problem in problems {
        eprintln!("dg-myq: settings: {problem}");
    }
    let levels = Arc::new(AudioLevels {
        microphone: AtomicI32::new(settings.get(MICROPHONE).expect("microphone setting")),
        speaker: AtomicI32::new(settings.get(SPEAKER).expect("speaker setting")),
    });
    (settings.sparse(), levels)
}

impl AudioLevels {
    pub fn apply(&self, slot: u16, value: i32) {
        match slot {
            MICROPHONE => self.microphone.store(value, Ordering::Relaxed),
            SPEAKER => self.speaker.store(value, Ordering::Relaxed),
            _ => {}
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    pub fn microphone(&self) -> i32 {
        self.microphone.load(Ordering::Relaxed)
    }

    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    pub fn speaker(&self) -> i32 {
        self.speaker.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientation_changes_keep_the_other_axis() {
        let native = Orientation {
            mirror: false,
            flip: false,
        };
        let mirrored = native.updated(MIRROR, 1).unwrap();
        let rotated = mirrored.updated(FLIP, 1).unwrap();
        assert_eq!(native.driver_mode(), 3);
        assert_eq!(mirrored.driver_mode(), 1);
        assert_eq!(rotated.driver_mode(), 0);
        assert_eq!(rotated.updated(MIRROR, 0).unwrap().driver_mode(), 2);
    }

    #[test]
    fn anti_flicker_select_matches_stock_driver_shutter_requests() {
        let spec = SPECS.iter().find(|spec| spec.slot == ANTI_FLICKER).unwrap();
        for (option, ticks) in [
            ("off", 8_533_333),
            ("50hz", 10_240_000),
            ("60hz", 12_800_000),
        ] {
            let value = spec.parse(option).unwrap();
            assert_eq!(AntiFlicker::from_setting(value).shutter_ticks(), ticks);
        }
    }
}
