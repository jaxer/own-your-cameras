//! Feed the stock Goke encoder into the shared RTSP server.
use super::audio::Workers as AudioWorkers;
use super::capture_settings::CaptureSettings;
use super::descriptor::CaptureClock;
use super::exposure;
use super::infrared::run_lighting;
use super::onvif;
use super::video::{self, AccessUnit, CAPTURE_TIMEOUT, Frame, KEYFRAME_RETRY, Video};
use super::{Auxiliary, InfraredPosition, IrMode, VideoControls, retry_video_startup};
use crate::STOP;
use crate::controls::{self, AudioLevels, VideoSettings};
use camera_onvif::snapshot::Waiters;
use camera_transport::rtsp::hub::{Hub, VideoLimits};
use camera_transport::rtsp::proto::Credentials;
use camera_transport::rtsp::server::{
    self, Backchannel, Config, MAIN_PATH, MAIN_PCMU_PATH, ServerLimits, StreamPath,
};
use std::io;
use std::net::{SocketAddrV4, TcpListener};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::sync_channel;
use std::thread;
use std::time::{Duration, Instant};

const STOP_SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];
const VIDEO_LIMITS: VideoLimits = VideoLimits {
    max_au_bytes: 1024 * 1024,
    retained_bytes: 2 * 1024 * 1024,
    queue: 4,
    max_nals: 256,
};
const RTSP_LIMITS: ServerLimits = ServerLimits {
    connections: 6,
    thread_stack_bytes: Some(96 * 1024),
};

extern "C" fn stop_capture(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

pub fn install_stop_handlers() -> io::Result<()> {
    // SAFETY: The Linux record admits zero flags, an empty mask and a null restorer.
    let mut handler: libc::sigaction = unsafe { std::mem::zeroed() };
    handler.sa_sigaction = stop_capture as *const () as libc::sighandler_t;
    // SAFETY: The signal set is initialized before any call reads it.
    let mut signals: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe { libc::sigemptyset(&raw mut signals) };
    for signal in STOP_SIGNALS {
        // SAFETY: The handler only stores to an atomic and the masks are initialized.
        if unsafe {
            libc::sigaddset(&raw mut signals, signal);
            libc::sigemptyset(&raw mut handler.sa_mask);
            libc::sigaction(signal, &raw const handler, std::ptr::null_mut())
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: signals contains the configured stop signals.
    let error = unsafe {
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const signals, std::ptr::null_mut())
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    Ok(())
}

struct EncodedStream {
    hub: Arc<Hub>,
    clock: CaptureClock,
    started: Instant,
}

impl EncodedStream {
    fn new() -> Self {
        Self {
            hub: Hub::with_limits(VIDEO_LIMITS),
            clock: CaptureClock::default(),
            started: Instant::now(),
        }
    }

    fn publish(&mut self, unit: AccessUnit, bytes: Vec<u8>, ticks: u32) {
        if unit.picture || unit.sps || unit.pps {
            let pts = if unit.picture {
                self.clock
                    .stamp(ticks, self.started.elapsed().as_micros() as u64)
            } else {
                self.clock.last()
            };
            self.hub.publish(unit.idr, pts, bytes);
        }
    }
}

fn broadcast(
    video: &Video,
    stream: &mut EncodedStream,
    settings: &mut CaptureSettings,
    snapshots: Option<&Waiters>,
    healthy: impl Fn() -> bool,
) -> io::Result<()> {
    let mut last_picture = Instant::now();
    let mut next_keyframe_request = Instant::now();
    let mut keyframe_error_logged = false;
    while !STOP.load(Ordering::Relaxed) && healthy() {
        settings.poll(video)?;
        if Instant::now() >= next_keyframe_request && stream.hub.awaiting_keyframe() {
            next_keyframe_request = Instant::now() + KEYFRAME_RETRY;
            if let Err(error) = video.request_idr()
                && error.kind() != io::ErrorKind::Interrupted
                && !keyframe_error_logged
            {
                eprintln!("dg-myq: request a viewer key frame: {error}");
                keyframe_error_logged = true;
            }
        }
        match video.capture(snapshots.is_some_and(Waiters::wanted))? {
            Frame::Main { bytes, ticks } => {
                let unit = video::classify(&bytes)?;
                if unit.picture {
                    last_picture = Instant::now();
                }
                stream.publish(unit, bytes, ticks);
            }
            Frame::Snapshot(bytes) => {
                if let Some(snapshots) = snapshots {
                    snapshots.answer(Ok(bytes));
                }
            }
            Frame::NoDescriptor => thread::sleep(Duration::from_millis(5)),
            Frame::SkippedDescriptor => {}
        }
        if !STOP.load(Ordering::Relaxed) && last_picture.elapsed() >= CAPTURE_TIMEOUT {
            return Err(io::Error::other(
                "the Goke encoder stopped delivering pictures",
            ));
        }
    }
    Ok(())
}

pub(super) fn spawn_worker(
    name: &str,
    run: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> io::Result<thread::JoinHandle<io::Result<()>>> {
    // Audio and RTSP workers inherit blocked capture signals. The interval
    // timer and orderly-stop signals wake the video driver on the main thread.
    // SAFETY: Both records are C signal sets. libc initializes each before it is read.
    let mut signals: libc::sigset_t = unsafe { std::mem::zeroed() };
    let mut previous: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: The initialized inputs and writable output live through pthread_sigmask.
    let mask_error = unsafe {
        libc::sigemptyset(&raw mut signals);
        for signal in [libc::SIGALRM, STOP_SIGNALS[0], STOP_SIGNALS[1]] {
            libc::sigaddset(&raw mut signals, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const signals, &raw mut previous)
    };
    if mask_error != 0 {
        return Err(io::Error::from_raw_os_error(mask_error));
    }
    let worker = thread::Builder::new()
        .name(name.into())
        .stack_size(128 * 1024)
        .spawn(run);
    // SAFETY: The successful SIG_BLOCK call saved this thread's previous mask.
    let mask_error = unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const previous, std::ptr::null_mut())
    };
    if mask_error != 0 {
        STOP.store(true, Ordering::Relaxed);
        if let Ok(worker) = worker {
            let _ = worker.join();
        }
        return Err(io::Error::from_raw_os_error(mask_error));
    }
    worker
}

pub(super) fn join_worker(
    worker: thread::JoinHandle<io::Result<()>>,
    name: &str,
) -> io::Result<()> {
    worker
        .join()
        .unwrap_or_else(|_| Err(io::Error::other(format!("{name} worker panicked"))))
}

fn serve_ready(
    video: &Video,
    mut stream: EncodedStream,
    address: SocketAddrV4,
    creds: Credentials,
    levels: Arc<AudioLevels>,
    settings: &mut CaptureSettings,
) -> io::Result<()> {
    let socket = TcpListener::bind(address)?;
    let audio = AudioWorkers::start(levels, stream.started);
    let capture = (|| {
        if STOP.load(Ordering::Relaxed) {
            return Ok(());
        }
        let cfg = Arc::new(Config {
            streams: [MAIN_PATH, MAIN_PCMU_PATH]
                .into_iter()
                .map(|path| {
                    StreamPath::new(path, Arc::clone(&stream.hub))
                        .audio(Some(Arc::clone(&audio.microphone)))
                        .backchannel(Backchannel::Pcmu)
                })
                .collect(),
            creds: Some(creds.clone()),
            talk: Some(Arc::clone(&audio.talk)),
        });
        let rtsp = spawn_worker("rtsp", move || {
            server::serve_with_limits(&socket, cfg, &STOP, None, RTSP_LIMITS)
        })?;
        println!("Goke RTSP main stream listening on {address}");
        let snapshots = video
            .snapshot_enabled()
            .then(|| Arc::new(Waiters::default()));
        let onvif = match onvif::start(
            address,
            creds,
            snapshots.clone(),
            Arc::clone(&audio.microphone),
            Arc::clone(&audio.talk),
            || {
                let params = stream
                    .hub
                    .params()
                    .ok_or_else(|| io::Error::other("H.264 parameters unavailable"))?;
                video.encoding(&params.sps)
            },
        ) {
            Ok(worker) => worker,
            Err(error) => {
                eprintln!("dg-myq: ONVIF startup: {error}");
                None
            }
        };
        settings.set_encoding(onvif.as_ref().map(|worker| Arc::clone(&worker.video)));
        let statistics = settings.statistics().and_then(|(setup, white_balance)| {
            video
                .statistics_device(&setup)
                .and_then(|device| {
                    let scene = settings.scene();
                    spawn_worker("luma", move || {
                        if let Err(error) = exposure::monitor(device, scene, white_balance) {
                            eprintln!("dg-myq: read ISP statistics: {error}");
                        }
                        Ok(())
                    })
                })
                .inspect_err(|error| eprintln!("dg-myq: start ISP statistics: {error}"))
                .ok()
        });
        let capture = broadcast(video, &mut stream, settings, snapshots.as_deref(), || {
            !rtsp.is_finished()
        });
        STOP.store(true, Ordering::Relaxed);
        if let Some(worker) = statistics
            && let Err(error) = join_worker(worker, "luma")
        {
            eprintln!("dg-myq: read ISP statistics: {error}");
        }
        if let Some(snapshots) = snapshots {
            snapshots.answer(Err("snapshot: capture stopped".to_owned()));
        }
        if let Some(worker) = onvif {
            let _ = join_worker(worker.thread, "ONVIF");
        }
        capture.and(join_worker(rtsp, "RTSP"))
    })();
    STOP.store(true, Ordering::Relaxed);
    audio.join();
    capture
}

pub fn serve_media(
    levels: Arc<AudioLevels>,
    initial_video: VideoSettings,
    initial_ir: i32,
    auxiliary: Option<Auxiliary>,
) -> io::Result<()> {
    let address: SocketAddrV4 = crate::required("RTSP_ADDRESS")?
        .parse()
        .map_err(|_| io::Error::other("set RTSP_ADDRESS to an IPv4 address and TCP port"))?;
    let ip = address.ip();
    if !(ip.is_private() || ip.is_loopback()) || address.port() == 0 {
        return Err(io::Error::other(
            "RTSP_ADDRESS must use a private or loopback IPv4 address and a nonzero port",
        ));
    }
    let creds = Credentials {
        user: crate::required("RTSP_USERNAME")?,
        password: crate::required("RTSP_PASSWORD")?,
    };
    install_stop_handlers()?;
    let stopped = || STOP.load(Ordering::Relaxed);
    if stopped() {
        return Ok(());
    }
    let (updates, video_requests) = sync_channel(1);
    let infrared = Arc::new(InfraredPosition::default());
    let mut settings = CaptureSettings::new(video_requests, Arc::clone(&infrared), initial_video);
    let scene = settings.scene();
    let lighting_and_settings = spawn_worker("settings", move || {
        let mut saved_ir = initial_ir;
        if let Some(run) = auxiliary {
            if let Err(error) = run(VideoControls {
                updates,
                scene: Arc::clone(&scene),
                infrared: Arc::clone(&infrared),
            }) {
                eprintln!("dg-myq: MQTT: {error}");
            }
            if !stopped() {
                saved_ir = controls::load()
                    .0
                    .get(controls::IR_MODE)
                    .unwrap_or(initial_ir);
            }
        }
        run_lighting(IrMode::from_setting(saved_ir), &infrared, &scene);
        Ok(())
    })?;
    let snapshots = std::env::var_os("ONVIF_PORT").is_some();
    let capture = retry_video_startup(snapshots, stopped, |snapshots| {
        let mut stream = EncodedStream::new();
        video::with_capture(Some(initial_video), snapshots, |video| {
            let ready = video::wait_for_idr(video, stopped, |unit, bytes, ticks| {
                stream.publish(unit, bytes, ticks)
            })?;
            if ready.is_none() || stopped() {
                return Ok(());
            }
            if stream.hub.params().is_none() {
                return Err(io::Error::other(
                    "RTSP did not accept the encoder parameter sets",
                ));
            }
            settings.restore(video, initial_video)?;
            serve_ready(
                video,
                stream,
                address,
                creds.clone(),
                Arc::clone(&levels),
                &mut settings,
            )
        })
    });
    // Drop queued settings requests before joining the MQTT worker.
    drop(settings);
    STOP.store(true, Ordering::Relaxed);
    capture.and(join_worker(lighting_and_settings, "settings"))
}
