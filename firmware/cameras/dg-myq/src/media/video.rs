//! JXH42 video input and H.264 capture on the stock r8850 driver.
use super::chroma;
use super::contrast::GammaTable;
use super::descriptor::{DESCRIPTOR_WORDS, clock_ticks, frame_bounds, jpeg_length, stream_id};
use super::encoder::{H264, MAIN, Quantizers, interval_fps, main_interval, rate_control};
use super::exposure::{Exposure, Statistics, StatisticsSetup};
use super::goke::{
    load_dsp, open_device, stock_application, stock_tuning, verified_stock_file, verify_isp_driver,
    verify_media_driver,
};
use super::sharpness::SharpnessRequests;
use super::white_balance::ColorGains;
use crate::STOP;
use crate::controls::{AntiFlicker, Orientation, VideoSettings};
use camera_onvif::{H264Profile, VideoEncoding};
use camera_transport::annexb;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::process;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const SENSOR_MODE_720P: u32 = 39;
const SENSOR_25_FPS: u32 = 20_480_000;
const H264_FORMAT: u32 = 1;
const SNAPSHOT_STREAM: u8 = 3;
const SNAPSHOT_MASK: u32 = 1 << SNAPSHOT_STREAM;
const JPEG_SOURCE: u32 = 1;
const MJPEG_FORMAT: u32 = 2;
const JPEG_WIDTH: u32 = 640;
const JPEG_HEIGHT: u32 = 360;
const ENCODER_MODE: u32 = 0x8004_7652;
const ENTER_IDLE: u32 = 0x4004_7654;
const ENTER_PREVIEW: u32 = 0x650b;
const START_ENCODING: u32 = 0x4004_6541;
const STOP_ENCODING: u32 = 0x4004_6542;
const FORCE_IDR: u32 = 0x4004_653c;
const SET_FRAME_INTERVAL: u32 = 0x4004_6533;
const GET_FRAME_INTERVAL: u32 = 0xc004_6535;
const GET_RATE_CONTROL: u32 = 0xc004_6539;
const GET_GOP: u32 = 0x4004_653b;
const SET_GOP: u32 = 0x4004_653a;
const SET_RATE_CONTROL: u32 = 0x4004_6538;
const GET_H264: u32 = 0xc004_6540;
const SET_H264: u32 = 0x4004_653f;
const GET_QUANTIZERS: u32 = 0xc004_6545;
const SET_QUANTIZERS: u32 = 0x4004_6544;
const SET_SHUTTER: u32 = 0x4004_7307;
const GET_SHUTTER: u32 = 0x8004_7307;
const SET_GAIN: u32 = 0x4004_7308;
const GET_GAIN: u32 = 0x8004_7308;
const SET_ORIENTATION: u32 = 0x4004_730b;
const SET_STATISTICS_GEOMETRY: u32 = 0x4004_7000;
const SET_STATISTICS_FILTERS: u32 = 0x4004_7018;
const SET_STATISTICS_CLIP: u32 = 0x4004_701a;
const SET_WHITE_BALANCE: u32 = 0x4004_7007;
const SET_GAMMA: u32 = 0x4004_700a;
const SET_COLOR_MATRIX: u32 = 0x4004_700b;
const SET_CHROMA: u32 = 0x4004_700c;
const SET_SHARPEN_STRENGTH: u32 = 0x4004_700e;
const SET_SHARPEN_FILTER: u32 = 0x4004_700f;
const MAP_BITSTREAM: u32 = 0x8004_7614;
const GET_DESCRIPTOR: u32 = 0x8004_6537;
const GET_MJPEG: u32 = 0xc004_653e;
const SET_MJPEG: u32 = 0x4004_653d;
const BITSTREAM_BYTES: usize = 2 * 1024 * 1024;
const PAGE_BYTES: u32 = 4096;
pub(super) const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const KEYFRAME_RETRY: Duration = Duration::from_secs(1);
const MAX_NALS_PER_ACCESS_UNIT: usize = 64;
// Match the shared RTSP hub's parameter-set admission limit.
const MAX_PARAMETER_SET_BYTES: usize = 4096;
const COLOR_REGISTERS_OFFSET: usize = 0x2480;
const COLOR_MATRIX_OFFSET: usize = 0x80;

struct CaptureTimer;

extern "C" fn interrupt_capture(_: libc::c_int) {}

impl CaptureTimer {
    fn start() -> io::Result<Self> {
        // The media process owns the interval timer and keeps this signal on
        // the capture thread. Omit SA_RESTART to interrupt the driver wait.
        // SAFETY: Zeroed flags and restorer are valid for the Linux signal record.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = interrupt_capture as *const () as libc::sighandler_t;
        // SAFETY: The handler is a C function that returns without touching shared state.
        if unsafe {
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(libc::SIGALRM, &raw const action, std::ptr::null_mut())
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The signal set is initialized before use.
        let mut alarm: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: Both calls use the live signal set on this thread's stack.
        let error = unsafe {
            libc::sigemptyset(&raw mut alarm);
            libc::sigaddset(&raw mut alarm, libc::SIGALRM);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const alarm, std::ptr::null_mut())
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        Self::arm()?;
        Ok(Self)
    }

    fn arm() -> io::Result<()> {
        // SAFETY: An all-zero record represents a disarmed interval timer.
        let mut timer: libc::itimerval = unsafe { std::mem::zeroed() };
        timer.it_value.tv_sec = CAPTURE_TIMEOUT.as_secs() as _;
        // Keep interrupting after the deadline if the first signal landed
        // just before entering the ioctl.
        timer.it_interval.tv_sec = 1;
        // SAFETY: timer has valid timevals and belongs to the capture process.
        if unsafe { libc::setitimer(libc::ITIMER_REAL, &raw const timer, std::ptr::null_mut()) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for CaptureTimer {
    fn drop(&mut self) {
        // SAFETY: Capture owns ITIMER_REAL and cancels it without replacing the handler.
        unsafe { libc::alarm(0) };
    }
}

struct Bitstream {
    base: NonNull<u8>,
    address: u32,
}

impl Drop for Bitstream {
    fn drop(&mut self) {
        // SAFETY: This guard owns both adjacent views of the bitstream ring.
        unsafe { libc::munmap(self.base.as_ptr().cast(), 2 * BITSTREAM_BYTES) };
    }
}

pub(super) struct Video {
    mapping: Option<Bitstream>,
    file: File,
    started_preview: bool,
    started_encoder: bool,
    started_snapshot: bool,
}

pub(super) enum Frame {
    Main { bytes: Vec<u8>, ticks: u32 },
    Snapshot(Vec<u8>),
    NoDescriptor,
    SkippedDescriptor,
}

// ARM32 record consumed synchronously by the r8850 ISP.
#[repr(C)]
struct GammaRequest {
    enabled: u32,
    gains: [u32; 3],
    color_correction: [*const u8; 2],
    use_default_gamma: u32,
    gamma: *const GammaTable,
    reserved: u32,
}

const _: () =
    assert!(size_of::<GammaRequest>() == 36 && std::mem::offset_of!(GammaRequest, gamma) == 28);

impl Default for GammaRequest {
    fn default() -> Self {
        Self {
            enabled: 1,
            gains: [1 << 16; 3],
            color_correction: [std::ptr::null(); 2],
            use_default_gamma: 0,
            gamma: std::ptr::null(),
            reserved: 0,
        }
    }
}

pub(super) enum SettingError {
    NotApplied(io::Error),
    Apply(io::Error),
}

impl From<SettingError> for io::Error {
    fn from(error: SettingError) -> Self {
        match error {
            SettingError::NotApplied(error) | SettingError::Apply(error) => error,
        }
    }
}

impl Video {
    fn open() -> io::Result<Self> {
        verify_media_driver()?;
        let file = open_device("/dev/gk_video", libc::O_NONBLOCK)?;
        // SAFETY: file owns the live descriptor. The lock protects shared capture buffers.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut video = Self {
            mapping: None,
            file,
            started_preview: false,
            started_encoder: false,
            started_snapshot: false,
        };
        let mapping = video.query::<[u32; 2]>(MAP_BITSTREAM, "map bitstream")?;
        let [address, length] = mapping;
        if address == 0
            || !address.is_multiple_of(PAGE_BYTES)
            || length as usize != 2 * BITSTREAM_BYTES
            || address.checked_add(length).is_none()
        {
            return Err(io::Error::other("unexpected stock bitstream mapping"));
        }
        video.mapping = Some(Bitstream {
            base: NonNull::new(std::ptr::with_exposed_provenance_mut(address as usize))
                .expect("validated nonzero mapping address"),
            address,
        });
        Ok(video)
    }

    fn ioctl(&self, command: u32, argument: usize) -> io::Result<()> {
        // SAFETY: Private callers use the pinned request layout. Borrowed buffers
        // and any embedded pointers remain live through the synchronous call.
        let result = unsafe { libc::ioctl(self.file.as_raw_fd(), command as _, argument) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn request(&self, command: u32, argument: u32, name: &str) -> io::Result<()> {
        self.ioctl(command, argument as usize)
            .map_err(|error| io::Error::other(format!("{name}: {error}")))
    }

    fn get_into<T>(&self, command: u32, value: &mut T, name: &str) -> io::Result<()> {
        self.ioctl(command, std::ptr::from_mut(value) as usize)
            .map_err(|error| io::Error::other(format!("{name}: {error}")))
    }

    fn query<T: Default>(&self, command: u32, name: &str) -> io::Result<T> {
        let mut value = T::default();
        self.get_into(command, &mut value, name)?;
        Ok(value)
    }

    fn write<T>(&self, command: u32, value: &T, name: &str) -> io::Result<()> {
        self.ioctl(command, std::ptr::from_ref(value) as usize)
            .map_err(|error| io::Error::other(format!("{name}: {error}")))
    }

    fn setup_sensor(&self) -> io::Result<()> {
        self.write(0x4004_6902, &[0u32, 0], "select the built-in sensor")?;
        let format = self.query::<[u32; 32]>(0x8004_7302, "query the sensor format")?;
        if format[..4] != [SENSOR_MODE_720P, WIDTH, HEIGHT, SENSOR_25_FPS] {
            return Err(io::Error::other("expected the stock 720p25 sensor format"));
        }
        self.request(0x4004_7303, format[0], "set 720p sensor format")?;
        self.request(0x4004_7304, format[3], "set sensor frame period")?;
        let caps = self.query::<[u32; 6]>(0x8004_7305, "query sensor capabilities")?;
        if caps[..3] != [WIDTH, HEIGHT, SENSOR_25_FPS] || caps[3].to_le_bytes()[1] != 5 {
            return Err(io::Error::other("unsupported stock sensor capabilities"));
        }
        self.request(
            SET_SHUTTER,
            AntiFlicker::Off.shutter_ticks(),
            "set stock sensor exposure",
        )?;
        self.request(
            SET_GAIN,
            Exposure::fixed(AntiFlicker::Off).gain_request(),
            "set stock sensor gain",
        )
    }

    fn start_preview(&mut self, snapshot: bool) -> io::Result<()> {
        let mut limits = self.query::<[u32; 31]>(0x8004_7674, "get encoder resource limits")?;
        let dimensions = WIDTH | (HEIGHT << 16);
        limits[..4].copy_from_slice(&[
            dimensions,
            640 | (360 << 16),
            352 | (288 << 16),
            352 | (288 << 16),
        ]);
        limits[5] = 1;
        limits[11] = WIDTH;
        limits[12] = HEIGHT;
        if snapshot {
            // The driver validates each encoder's dimensions separately from its source.
            let snapshot_limit = 11 + 2 * usize::from(SNAPSHOT_STREAM);
            limits[snapshot_limit..snapshot_limit + 2].copy_from_slice(&[JPEG_WIDTH, JPEG_HEIGHT]);
        }
        limits[27] = (limits[27] & !0xff00) | ((1 + u32::from(snapshot)) << 8);
        limits[29] &= 0x00ff_ffff;
        limits[30] &= 0xffff_ff00;
        self.write(0x4004_7673, &limits, "set encoder resource limits")?;

        let width = WIDTH as u16;
        let height = HEIGHT as u16;
        // Each secondary buffer includes the main dimensions used for scaling.
        let source_formats: [u16; 20] = [
            width, height, 0, 640, 360, width, height, 0, 352, 288, width, height, 0, 0, 0, width,
            height, 0, 0, 0,
        ];
        self.write(0x4004_6524, &source_formats, "set source buffer formats")?;
        self.write(
            0x4004_6520,
            &[MAIN, u32::from(snapshot), 0, 0],
            "enable configured source buffers",
        )?;
        self.started_preview = true;
        self.request(ENTER_PREVIEW, 0, "enter video preview")?;
        Ok(())
    }

    fn start(&mut self, settings: Option<VideoSettings>, snapshot: bool) -> io::Result<()> {
        let mode = self.query::<u32>(ENCODER_MODE, "query encoder mode")?;
        match mode {
            0 | 255 => (),
            1 | 2 => {
                self.check_for_other_encoder_users()?;
                eprintln!("dg-myq: returning unowned encoder from mode {mode} to idle");
            }
            _ => return Err(io::Error::other("unsupported current encoder mode")),
        }
        // On this driver, ENTER_IDLE stops all streams when the mode is encoding.
        CaptureTimer::arm()?;
        self.request(ENTER_IDLE, 0, "prepare idle mode")?;
        if self.query::<u32>(ENCODER_MODE, "confirm idle mode")? != 0 {
            return Err(io::Error::other("the encoder did not reach idle"));
        }
        CaptureTimer::arm()?;
        load_dsp()?;

        if snapshot {
            match self.start_main(settings, true) {
                Ok(()) => {
                    if let Err(error) = self.start_snapshot() {
                        eprintln!("dg-myq: snapshot encoder: {error}");
                        CaptureTimer::arm()?;
                        self.stop_snapshot()?;
                    }
                    return Ok(());
                }
                Err(error) => {
                    eprintln!("dg-myq: retry video without the snapshot source: {error}");
                    CaptureTimer::arm()?;
                    self.stop()?;
                }
            }
        }
        self.start_main(settings, false)
    }

    fn check_for_other_encoder_users(&self) -> io::Result<()> {
        // The lock excludes other OYC workers. A bench tool may open the
        // device without taking the lock, so also check for live descriptors.
        let our_pid = process::id().to_string();
        let device = self.file.metadata()?.rdev();
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            if name == our_pid.as_str() || !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
                continue;
            }
            let fds = match fs::read_dir(entry.path().join("fd")) {
                Ok(fds) => fds,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for fd in fds {
                let info = match fs::metadata(fd?.path()) {
                    Ok(info) => info,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if info.file_type().is_char_device() && info.rdev() == device {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "another process has the encoder device open",
                    ));
                }
            }
        }
        Ok(())
    }

    fn start_main(&mut self, settings: Option<VideoSettings>, snapshot: bool) -> io::Result<()> {
        CaptureTimer::arm()?;
        self.setup_sensor()?;
        if let Some(settings) = settings {
            self.set_orientation(settings.orientation)?;
        }
        self.start_preview(snapshot)?;
        self.initialize_color_correction()?;

        let settings = settings.unwrap_or_default();
        if settings.anti_flicker != AntiFlicker::Off {
            self.set_anti_flicker(settings.anti_flicker)?;
        }
        self.set_fps(settings.fps)?;
        let mut format = [MAIN, 0, 0, 0];
        self.get_into(0xc004_6529, &mut format, "get main-stream format")?;
        format[0] = MAIN;
        format[1] = (format[1] & 0xffff_0000) | H264_FORMAT;
        format[2] = WIDTH | (HEIGHT << 16);
        format[3] = 0;
        self.write(0x4004_6528, &format, "set main H.264 format")?;
        self.configure_h264(settings)?;
        self.started_encoder = true;
        self.request(START_ENCODING, MAIN, "start main stream")
    }

    fn start_snapshot(&mut self) -> io::Result<()> {
        CaptureTimer::arm()?;
        // The stock app configures logical stream 3 on source 1 at about 3 fps.
        let interval = [SNAPSHOT_MASK, u32::from_le_bytes([7, 60, 0, 0])];
        self.write(SET_FRAME_INTERVAL, &interval, "set JPEG stream interval")?;
        let format = [
            SNAPSHOT_MASK,
            MJPEG_FORMAT | (JPEG_SOURCE << 8),
            JPEG_WIDTH | (JPEG_HEIGHT << 16),
            0,
        ];
        self.write(0x4004_6528, &format, "set snapshot stream format")?;
        let mut quality = [SNAPSHOT_MASK, 0, 0];
        self.get_into(GET_MJPEG, &mut quality, "read JPEG encoder settings")?;
        quality[0] = SNAPSHOT_MASK;
        quality[1] = (quality[1] & 0xffff_0000) | 1 | (50 << 8);
        self.write(SET_MJPEG, &quality, "set JPEG encoder settings")?;
        self.started_snapshot = true;
        self.request(START_ENCODING, SNAPSHOT_MASK, "start snapshot stream")
    }

    pub(super) fn snapshot_enabled(&self) -> bool {
        self.started_snapshot
    }

    fn configure_h264(&self, settings: VideoSettings) -> io::Result<()> {
        let stock_gop = VideoSettings::default().gop;
        let mut h264 = H264::query();
        self.get_into(GET_H264, &mut h264, "read H.264 options")?;
        h264.configure(settings.bitrate_kbps, stock_gop);
        let rate = rate_control(settings.bitrate_kbps);
        self.write(SET_RATE_CONTROL, &rate, "set H.264 rate control")?;
        self.write(SET_H264, &h264, "set stock H.264 profile and GOP")?;

        let mut quantizers = self.read_quantizers()?;
        quantizers.use_stock_defaults();
        self.write(SET_QUANTIZERS, &quantizers, "set stock H.264 quantizers")?;
        self.confirm_rate(rate)?;
        self.confirm_gop([MAIN, u32::from(stock_gop), 1])?;
        // The dedicated setter accepts the full GOP range. The full H.264
        // request has a narrower GOP limit in the stock driver.
        if settings.gop != stock_gop {
            self.set_gop(settings.gop)?;
        }
        Ok(())
    }

    pub(super) fn request_idr(&self) -> io::Result<()> {
        self.ioctl(FORCE_IDR, MAIN as usize)
    }

    pub(super) fn set_orientation(&self, orientation: Orientation) -> io::Result<()> {
        // The stock driver derives the Bayer pattern from the two axes when given 255.
        let video_input = [orientation.driver_mode(), 255];
        self.write(SET_ORIENTATION, &video_input, "set JXH42 orientation")
    }

    pub(super) fn set_anti_flicker(&self, mode: AntiFlicker) -> io::Result<()> {
        self.set_shutter(mode.shutter_ticks())
    }

    pub(super) fn set_shutter(&self, shutter: u32) -> io::Result<()> {
        self.request(SET_SHUTTER, shutter, "set JXH42 shutter")?;
        // The driver exposes the recorded request. It does not read the sensor's I²C registers.
        if self.query::<u32>(GET_SHUTTER, "read JXH42 shutter setting")? != shutter {
            return Err(io::Error::other(
                "JXH42 shutter setting differs from the request",
            ));
        }
        Ok(())
    }

    pub(super) fn set_gain(&self, exposure: Exposure) -> io::Result<()> {
        let gain = exposure.gain_request();
        self.request(SET_GAIN, gain, "set JXH42 gain")?;
        if self.query::<u32>(GET_GAIN, "read JXH42 gain setting")? != gain {
            return Err(io::Error::other(
                "JXH42 gain setting differs from the request",
            ));
        }
        Ok(())
    }

    pub(super) fn set_white_balance(&self, gain: ColorGains) -> io::Result<()> {
        self.write(
            SET_WHITE_BALANCE,
            &gain.request(),
            "set JXH42 white balance",
        )
    }

    pub(super) fn prepare_statistics(&self, setup: &StatisticsSetup) -> io::Result<()> {
        self.write(
            SET_STATISTICS_CLIP,
            &setup.clip_limits,
            "set ISP clipping limits",
        )?;
        self.write(
            SET_STATISTICS_GEOMETRY,
            &setup.geometry,
            "set ISP statistics geometry",
        )?;
        self.write(
            SET_STATISTICS_FILTERS,
            &setup.filters,
            "set ISP statistics filters",
        )
    }

    pub(super) fn statistics_device(&self, setup: &StatisticsSetup) -> io::Result<File> {
        CaptureTimer::arm()?;
        self.prepare_statistics(setup)?;
        // A duplicate is tied to the same open device and keeps the capture
        // lease alive until the bounds-checked statistics reader has stopped.
        self.file.try_clone()
    }

    pub(super) fn set_chroma(&self, request: &chroma::ChromaRequest) -> io::Result<()> {
        self.write(SET_CHROMA, request, "set JXH42 chroma table")
    }

    pub(super) fn set_color_matrix(&self, request: &chroma::MatrixRequest) -> io::Result<()> {
        self.write(SET_COLOR_MATRIX, request, "set JXH42 color matrix")
    }

    pub(super) fn set_sharpness(&self, requests: &SharpnessRequests) -> Result<(), SettingError> {
        self.write(
            SET_SHARPEN_STRENGTH,
            &requests.strength,
            "set JXH42 edge gain",
        )
        .map_err(SettingError::NotApplied)?;
        // The second request consumes pointers to the three tables synchronously.
        // If it fails, the first request may already have changed the ISP.
        self.write(
            SET_SHARPEN_FILTER,
            &requests.filter(),
            "set JXH42 edge filter",
        )
        .map_err(SettingError::Apply)
    }

    fn initialize_color_correction(&self) -> io::Result<()> {
        verify_isp_driver()?;
        let registers = verified_stock_file(
            "/etc/sensors/color_reg.bin",
            18_752,
            "344cda91844e10194b869d56be897633a7905588fa351375e7d8f8709e94126c",
        )?;
        let matrix = verified_stock_file(
            "/etc/sensors/color_matrix.bin",
            17_536,
            "fac0da6033c5f80ee86263f0e255ab06cc84f98105df9369cea1bd737fc9452e",
        )?;
        // The driver copies the 2,304-byte register table and 16,384-byte matrix
        // into DSP memory. Until then the luma output is flat even with live sensor data.
        let request = GammaRequest {
            color_correction: [
                registers[COLOR_REGISTERS_OFFSET..].as_ptr(),
                matrix[COLOR_MATRIX_OFFSET..].as_ptr(),
            ],
            ..GammaRequest::default()
        };
        self.write(SET_GAMMA, &request, "load factory color correction")
    }

    pub(super) fn set_gamma(&self, table: &GammaTable) -> io::Result<()> {
        let request = GammaRequest {
            gamma: std::ptr::from_ref(table),
            ..GammaRequest::default()
        };
        self.write(SET_GAMMA, &request, "set JXH42 contrast curve")
    }

    pub(super) fn set_bitrate(&self, bitrate_kbps: u32) -> Result<(), SettingError> {
        let target = rate_control(bitrate_kbps);
        let quantizers = self.read_quantizers().map_err(SettingError::NotApplied)?;
        self.write(SET_RATE_CONTROL, &target, "set H.264 bitrate")
            .map_err(SettingError::Apply)?;
        // The stock rate command also modifies the quantizer bounds.
        self.write(SET_QUANTIZERS, &quantizers, "restore H.264 quantizers")
            .map_err(SettingError::Apply)?;
        self.confirm_rate(target).map_err(SettingError::Apply)
    }

    pub(super) fn set_gop(&self, frames: u16) -> Result<(), SettingError> {
        let [_, _, idr_interval] = self.read_gop().map_err(SettingError::NotApplied)?;
        let target = [MAIN, u32::from(frames), idr_interval];
        self.write(SET_GOP, &target, "set H.264 keyframe interval")
            .map_err(SettingError::Apply)?;
        self.confirm_gop(target).map_err(SettingError::Apply)
    }

    pub(super) fn set_fps(&self, fps: u8) -> Result<(), SettingError> {
        self.write(
            SET_FRAME_INTERVAL,
            &main_interval(fps),
            "set main-stream interval",
        )
        .map_err(SettingError::Apply)?;
        if self.read_fps().map_err(SettingError::Apply)? != u32::from(fps) {
            return Err(SettingError::Apply(io::Error::other(
                "main-stream frame rate readback differs from request",
            )));
        }
        Ok(())
    }

    fn confirm_rate(&self, target: [u32; 5]) -> io::Result<()> {
        if self.read_rate()?[1..] != target[1..] {
            return Err(io::Error::other(
                "H.264 bitrate readback differs from request",
            ));
        }
        Ok(())
    }

    fn confirm_gop(&self, target: [u32; 3]) -> io::Result<()> {
        if self.read_gop()?[1..] != target[1..] {
            return Err(io::Error::other("H.264 GOP readback differs from request"));
        }
        Ok(())
    }

    fn read_rate(&self) -> io::Result<[u32; 5]> {
        let mut rate = [MAIN, 0, 0, 0, 0];
        self.get_into(GET_RATE_CONTROL, &mut rate, "read main-stream rate control")?;
        Ok(rate)
    }

    fn read_gop(&self) -> io::Result<[u32; 3]> {
        let mut gop = [MAIN, 0, 0];
        self.get_into(GET_GOP, &mut gop, "read main-stream GOP length")?;
        Ok(gop)
    }

    fn read_fps(&self) -> io::Result<u32> {
        let mut interval = [MAIN, 0];
        self.get_into(
            GET_FRAME_INTERVAL,
            &mut interval,
            "read main-stream interval",
        )?;
        interval_fps(interval[1]).ok_or_else(|| io::Error::other("unexpected main-stream interval"))
    }

    fn read_quantizers(&self) -> io::Result<Quantizers> {
        let mut quantizers = Quantizers::query();
        self.get_into(GET_QUANTIZERS, &mut quantizers, "read H.264 quantizers")?;
        Ok(quantizers)
    }

    pub(super) fn encoding(&self, sps: &[u8]) -> io::Result<VideoEncoding> {
        let profile = match sps.get(1) {
            Some(66) => H264Profile::Baseline,
            Some(77) => H264Profile::Main,
            Some(100) => H264Profile::High,
            _ => return Err(io::Error::other("unrecognized H.264 profile")),
        };
        let rate = self.read_rate()?;
        let bitrate = match rate[1].to_le_bytes()[0] {
            0 | 2 => rate[2], // Constant rate uses the target field.
            1 | 3 => rate[4], // Variable rate uses the maximum field.
            _ => return Err(io::Error::other("unrecognized H.264 rate control")),
        };
        // The driver copies three words. The third is separate from the GOP length.
        let gop = self.read_gop()?;
        if bitrate < 1000 || gop[1] == 0 {
            return Err(io::Error::other("main-stream rate control or GOP is unset"));
        }
        Ok(VideoEncoding {
            width: WIDTH,
            height: HEIGHT,
            fps: self.read_fps()?,
            bitrate_kbps: bitrate.div_ceil(1000),
            gop: gop[1],
            profile,
        })
    }

    pub(super) fn capture(&self, want_snapshot: bool) -> io::Result<Frame> {
        let mapping = self.mapping.as_ref().expect("an open video has a mapping");
        let mut descriptor = [0u32; DESCRIPTOR_WORDS];
        if let Err(error) = self.ioctl(GET_DESCRIPTOR, descriptor.as_mut_ptr() as usize) {
            // r8850 returns EFAULT on an empty polling deadline and EIO on a
            // discarded descriptor even with a valid userspace ring.
            if matches!(
                error.raw_os_error(),
                Some(libc::EAGAIN | libc::EINTR | libc::EFAULT | libc::EIO)
            ) {
                return Ok(Frame::NoDescriptor);
            }
            return Err(error);
        }
        let stream = stream_id(&descriptor);
        let jpeg = stream == SNAPSHOT_STREAM && self.started_snapshot && want_snapshot;
        if stream != 0 && !jpeg {
            return Ok(Frame::SkippedDescriptor);
        }
        let bounds = frame_bounds(&descriptor, mapping.address, BITSTREAM_BYTES, stream);
        let (offset, size) = match bounds {
            Ok(Some(bounds)) => bounds,
            Ok(None) => return Ok(Frame::SkippedDescriptor),
            Err(error) if jpeg => {
                eprintln!("dg-myq: snapshot descriptor: {error}");
                return Ok(Frame::SkippedDescriptor);
            }
            Err(error) => return Err(error),
        };
        let mut bytes = vec![0; size];
        // SAFETY: frame_bounds checked the full range in the double-mapped ring.
        // The destination is a separate allocation of size bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                mapping.base.as_ptr().add(offset),
                bytes.as_mut_ptr(),
                size,
            );
        }
        if jpeg {
            let Some(length) = jpeg_length(&bytes) else {
                return Ok(Frame::SkippedDescriptor);
            };
            bytes.truncate(length);
            Ok(Frame::Snapshot(bytes))
        } else {
            Ok(Frame::Main {
                bytes,
                ticks: clock_ticks(&descriptor),
            })
        }
    }

    fn stop_snapshot(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.started_snapshot) {
            self.request(STOP_ENCODING, SNAPSHOT_MASK, "stop snapshot stream")?;
        }
        Ok(())
    }

    fn stop(&mut self) -> io::Result<()> {
        let snapshot = self.stop_snapshot();
        let encoder = if std::mem::take(&mut self.started_encoder) {
            self.request(STOP_ENCODING, MAIN, "stop main stream")
        } else {
            Ok(())
        };
        let preview = if std::mem::take(&mut self.started_preview) {
            self.request(ENTER_IDLE, 0, "return to idle")
        } else {
            Ok(())
        };
        snapshot.and(encoder).and(preview)
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[derive(Default)]
pub(super) struct AccessUnit {
    pub sps: bool,
    pub pps: bool,
    pub idr: bool,
    pub picture: bool,
}

pub(super) fn classify(bytes: &[u8]) -> io::Result<AccessUnit> {
    // Bound how many slice references the Annex B parser allocates.
    if bytes
        .windows(3)
        .filter(|window| *window == [0, 0, 1])
        .take(MAX_NALS_PER_ACCESS_UNIT + 1)
        .count()
        > MAX_NALS_PER_ACCESS_UNIT
    {
        return Err(io::Error::other(
            "too many NAL units in a main-stream access unit",
        ));
    }
    let mut unit = AccessUnit::default();
    for nal in annexb::nal_slices(bytes) {
        match (nal[0] & 0x9f, nal.len()) {
            (7, 5..=MAX_PARAMETER_SET_BYTES) => unit.sps = true,
            (8, 2..=MAX_PARAMETER_SET_BYTES) => unit.pps = true,
            (5, 3..) => unit.idr = true,
            (1, 3..) => unit.picture = true,
            _ if matches!(nal[0] & 31, 7 | 8) => {
                return Err(io::Error::other("invalid H.264 parameter set"));
            }
            _ => {}
        }
    }
    unit.picture |= unit.idr;
    Ok(unit)
}

pub(super) fn wait_for_idr(
    video: &Video,
    stopped: impl Fn() -> bool,
    mut publish: impl FnMut(AccessUnit, Vec<u8>, u32),
) -> io::Result<Option<usize>> {
    let mut next_retry = Instant::now();
    let deadline = next_retry + CAPTURE_TIMEOUT;
    let mut parameter_sets = [false; 2];
    let mut frames = 0;
    let mut pictures = 0;
    let mut empty_reads = 0;
    let mut skipped = 0;
    let mut keyframe_error_logged = false;
    while !stopped() && Instant::now() < deadline {
        let now = Instant::now();
        if now >= next_retry {
            next_retry = now + KEYFRAME_RETRY;
            if let Err(error) = video.request_idr()
                && !keyframe_error_logged
            {
                eprintln!("dg-myq: request a startup key frame: {error}");
                keyframe_error_logged = true;
            }
        }
        let (bytes, ticks) = match video.capture(false)? {
            Frame::Main { bytes, ticks } => (bytes, ticks),
            Frame::NoDescriptor => {
                empty_reads += 1;
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            Frame::SkippedDescriptor | Frame::Snapshot(_) => {
                skipped += 1;
                continue;
            }
        };
        if stopped() || Instant::now() >= deadline {
            break;
        }
        frames += 1;
        let unit = classify(&bytes)?;
        pictures += usize::from(unit.picture);
        parameter_sets[0] |= unit.sps;
        parameter_sets[1] |= unit.pps;
        let ready = unit.idr && parameter_sets == [true, true];
        publish(unit, bytes, ticks);
        if ready {
            return Ok(Some(frames));
        }
    }
    if stopped() {
        return Ok(None);
    }
    let [sps, pps] = parameter_sets;
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "H.264 startup timed out: {frames} access units, {pictures} pictures, {empty_reads} empty reads, {skipped} skipped records, SPS={sps}, PPS={pps}"
        ),
    ))
}

pub(super) fn with_capture<T>(
    settings: Option<VideoSettings>,
    snapshot: bool,
    run: impl FnOnce(&mut Video) -> io::Result<T>,
) -> io::Result<T> {
    let _timer = CaptureTimer::start()?;
    let mut video = Video::open()?;
    let capture = video
        .start(settings, snapshot)
        .and_then(|_| CaptureTimer::arm())
        .and_then(|_| run(&mut video));
    match (capture, video.stop()) {
        (Ok(result), Ok(())) => Ok(result),
        (Err(failure), Err(cleanup)) => Err(io::Error::other(format!(
            "{failure}. Camera cleanup failed ({cleanup})"
        ))),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
    }
}

pub fn check_video() -> io::Result<()> {
    let frames = with_capture(None, false, |video| {
        wait_for_idr(video, || false, |_, _, _| {})
    })?
    .expect("diagnostic capture never cancels");
    println!("Found H.264 SPS, PPS and IDR NAL units in {frames} main-stream access units");
    Ok(())
}

pub fn check_exposure() -> io::Result<()> {
    verify_isp_driver()?;
    let setup = StatisticsSetup::from_stock(&stock_tuning()?, &stock_application()?)?;
    let check_stop = || {
        if STOP.load(Ordering::Relaxed) {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "exposure check interrupted",
            ))
        } else {
            Ok(())
        }
    };
    check_stop()?;
    with_capture(None, false, |video| {
        check_stop()?;
        video.prepare_statistics(&setup)?;
        CaptureTimer::arm()?;
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        let mut stats = Statistics::new();
        for sample in 1..=3 {
            let luma = loop {
                check_stop()?;
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "ISP statistics deadline",
                    ));
                }
                if let Some(luma) = stats
                    .read(&video.file)
                    .map_err(|error| io::Error::other(format!("read ISP statistics: {error}")))?
                {
                    break luma;
                }
            };
            check_stop()?;
            println!(
                "sample={sample} luma_tiles={} mean={} min={} max={}",
                luma.tiles, luma.mean, luma.min, luma.max
            );
        }
        Ok(())
    })
}
