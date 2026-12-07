//! The fixed DG-MYQ profile on the shared ONVIF HTTP service.
use crate::controls::SENSOR_FPS;
use camera_onvif::snapshot::Waiters;
use camera_onvif::{
    DeviceIdentity, MediaProfile, OnvifCamera, PtzPort, SnapshotError, VideoEncoding,
};
use camera_transport::MAIN_PCMU_PATH;
use camera_transport::rtsp::{audio::AudioHub, talk::Talkback};
use std::sync::{Arc, RwLock};
use std::time::Instant;

struct FixedCamera {
    identity: DeviceIdentity,
    video: Arc<RwLock<VideoEncoding>>,
    snapshots: Option<Arc<Waiters>>,
    microphone: Arc<AudioHub>,
    speaker: Arc<Talkback>,
}

impl OnvifCamera for FixedCamera {
    fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    fn profiles(&self) -> Vec<MediaProfile> {
        vec![MediaProfile {
            token: "main",
            stream_path: MAIN_PCMU_PATH,
            video: *self.video.read().unwrap_or_else(|error| error.into_inner()),
            audio: self.microphone.is_available(),
        }]
    }

    fn video_source_fps(&self, _: &MediaProfile) -> u32 {
        u32::from(SENSOR_FPS)
    }

    fn audio_output(&self) -> bool {
        self.speaker.is_available()
    }

    fn ptz(&self) -> Option<&dyn PtzPort> {
        None
    }

    fn digital_inputs(&self) -> &[&'static str] {
        &[]
    }

    fn supports_snapshot(&self) -> bool {
        self.snapshots.is_some()
    }

    fn snapshot(&self, deadline: Instant) -> Result<Vec<u8>, SnapshotError> {
        self.snapshots
            .as_ref()
            .ok_or(SnapshotError::NotReady)?
            .wait(deadline)
            .map_err(SnapshotError::Failed)
    }
}

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub(super) struct Worker {
    pub thread: std::thread::JoinHandle<std::io::Result<()>>,
    pub video: Arc<RwLock<VideoEncoding>>,
}

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub(super) fn start<F>(
    rtsp: std::net::SocketAddrV4,
    credentials: camera_transport::Credentials,
    snapshots: Option<Arc<Waiters>>,
    microphone: Arc<AudioHub>,
    speaker: Arc<Talkback>,
    encoding: F,
) -> std::io::Result<Option<Worker>>
where
    F: FnOnce() -> std::io::Result<VideoEncoding>,
{
    use super::streaming::spawn_worker;
    use crate::STOP;
    use camera_onvif::http::{self, OnvifServer};
    use camera_onvif::{HttpLimits, Product};
    use camera_transport::sntp;
    use std::io;
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    let Some(value) = std::env::var_os("ONVIF_PORT") else {
        return Ok(None);
    };
    let port = value
        .to_str()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|&port| port != 0 && port != rtsp.port())
        .ok_or_else(|| io::Error::other("set ONVIF_PORT to a distinct nonzero TCP port"))?;
    let ntp = crate::required("NTP_HOST")?
        .parse::<Ipv4Addr>()
        .ok()
        .filter(Ipv4Addr::is_private)
        .ok_or_else(|| {
            io::Error::other("set NTP_HOST to an owner-controlled private IPv4 address")
        })?;
    let video = Arc::new(RwLock::new(encoding()?));
    let address = SocketAddrV4::new(*rtsp.ip(), port);
    let loopback = rtsp.ip().is_loopback();
    let clock = sntp::Keeper {
        servers: vec![ntp.to_string()],
        log: |line| eprintln!("dg-myq: {line}"),
    };
    let identity = camera_onvif::identity(
        Product {
            manufacturer: "Digoo".into(),
            model: "DG-MYQ".into(),
            firmware: env!("CARGO_PKG_VERSION").into(),
            hardware: "T821-B0".into(),
            name: std::env::var("CAMERA_NAME").unwrap_or_else(|_| "DG-MYQ".into()),
            ntp: clock.servers.clone(),
            dhcp: !loopback,
        },
        Some(if loopback { "lo" } else { "wlan0" }),
    );
    let server = OnvifServer::new(
        Arc::new(FixedCamera {
            identity,
            video: Arc::clone(&video),
            snapshots,
            microphone,
            speaker,
        }),
        credentials,
        rtsp.port(),
        HttpLimits::DEFAULT,
    );
    let thread = spawn_worker("onvif", move || {
        let clock_stop = Arc::new(AtomicBool::new(false));
        let synced = Arc::new(AtomicBool::new(false));
        let time_worker = clock.spawn_synced(Arc::clone(&clock_stop), Arc::clone(&synced))?;
        // A cold boot may start at the Unix epoch. UsernameToken clients need real time.
        while !synced.load(Ordering::Relaxed) && !STOP.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
        let result = if STOP.load(Ordering::Relaxed) {
            Ok(())
        } else {
            TcpListener::bind(address).and_then(|listener| {
                println!("Goke ONVIF HTTP listening on {address}");
                http::serve(&listener, server, &STOP)
            })
        };
        clock_stop.store(true, Ordering::Relaxed);
        let _ = time_worker.join();
        if let Err(error) = result {
            eprintln!("dg-myq: ONVIF: {error}");
        }
        Ok(())
    })?;
    Ok(Some(Worker { thread, video }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use camera_onvif::events::PullPointBook;
    use camera_onvif::service::{Context, Reply, handle};
    use camera_onvif::{H264Profile, soap};
    use std::time::{Duration, SystemTime};

    fn camera(snapshots: Option<Arc<Waiters>>) -> FixedCamera {
        FixedCamera {
            identity: DeviceIdentity::default(),
            video: Arc::new(RwLock::new(VideoEncoding {
                width: 1280,
                height: 720,
                fps: 25,
                bitrate_kbps: 768,
                gop: 25,
                profile: H264Profile::Main,
            })),
            snapshots,
            microphone: AudioHub::with_format(camera_transport::microphone::Format::Pcmu8k),
            speaker: Talkback::pcmu_only(),
        }
    }

    #[test]
    fn fixed_profile_reports_pcmu_and_omits_unsupported_snapshot() {
        let camera = camera(None);
        let context = Context {
            now: SystemTime::UNIX_EPOCH,
            http_host: "127.0.0.1:8080",
            host: "127.0.0.1",
            rtsp_port: 8554,
            http_port: 8080,
            camera: &camera,
            subscription: None,
        };
        let mut book = PullPointBook::new(&[]);
        let mut rpc = |action| {
            let xml = format!(
                "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" xmlns:m=\"http://www.onvif.org/ver10/media/wsdl\"><s:Body>{action}</s:Body></s:Envelope>"
            );
            handle(&soap::parse(xml.as_bytes()).unwrap(), &context, &mut book)
        };
        assert!(
            matches!(rpc("<m:GetProfiles/>"), Reply::Ok(body) if body.contains("G711") && body.contains("<tt:Width>1280</tt:Width>") && !body.contains("PTZConfiguration"))
        );
        assert!(
            matches!(rpc("<m:GetStreamUri><m:ProfileToken>main</m:ProfileToken></m:GetStreamUri>"), Reply::Ok(body) if body.contains("rtsp://127.0.0.1:8554/main_pcmu"))
        );
        assert!(
            matches!(rpc("<m:GetServiceCapabilities/>"), Reply::Ok(body) if body.contains("SnapshotUri=\"false\""))
        );
        assert!(matches!(
            rpc("<m:GetSnapshotUri><m:ProfileToken>main</m:ProfileToken></m:GetSnapshotUri>"),
            Reply::Fault(_)
        ));
        {
            let mut encoding = camera.video.write().unwrap();
            encoding.bitrate_kbps = 1600;
            encoding.gop = 75;
            encoding.fps = 12;
        }
        assert!(
            matches!(rpc("<m:GetProfiles/>"), Reply::Ok(body) if body.contains("<tt:BitrateLimit>1600</tt:BitrateLimit>") && body.contains("<tt:GovLength>75</tt:GovLength>") && body.contains("<tt:FrameRateLimit>12</tt:FrameRateLimit>"))
        );
        assert!(
            matches!(rpc("<m:GetVideoSources/>"), Reply::Ok(body) if body.contains("<tt:Framerate>25</tt:Framerate>"))
        );

        camera.microphone.set_available(false);
        assert!(
            matches!(rpc("<m:GetProfiles/>"), Reply::Ok(body) if body.contains("AudioOutputConfiguration") && !body.contains("AudioEncoderConfiguration"))
        );
        assert!(
            matches!(rpc("<m:GetAudioSources/>"), Reply::Ok(body) if !body.contains("<trt:AudioSources "))
        );
        assert!(matches!(
            rpc("<m:GetAudioEncoderConfigurationOptions/>"),
            Reply::Fault(_)
        ));

        camera.microphone.set_available(true);
        camera.speaker.set_available(false);
        assert!(
            matches!(rpc("<m:GetProfiles/>"), Reply::Ok(body) if body.contains("G711") && !body.contains("AudioOutputConfiguration"))
        );
        assert!(
            matches!(rpc("<m:GetAudioSources/>"), Reply::Ok(body) if body.contains("<tt:Channels>1</tt:Channels>"))
        );
    }

    #[test]
    fn snapshot_uri_is_advertised_when_capture_owns_a_snapshot_queue() {
        let waiters = Arc::new(Waiters::default());
        let camera = camera(Some(Arc::clone(&waiters)));
        let request = soap::parse(br#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:m="http://www.onvif.org/ver10/media/wsdl"><s:Body><m:GetSnapshotUri><m:ProfileToken>main</m:ProfileToken></m:GetSnapshotUri></s:Body></s:Envelope>"#).unwrap();
        let context = Context {
            now: SystemTime::UNIX_EPOCH,
            http_host: "127.0.0.1:8080",
            host: "127.0.0.1",
            rtsp_port: 8554,
            http_port: 8080,
            camera: &camera,
            subscription: None,
        };
        let reply = handle(&request, &context, &mut PullPointBook::new(&[]));
        assert!(
            matches!(reply, Reply::Ok(body) if body.contains("http://127.0.0.1:8080/snapshot.jpg"))
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        std::thread::scope(|scope| {
            let request = scope.spawn(|| camera.snapshot(deadline).unwrap());
            while Instant::now() < deadline && !waiters.wanted() {
                std::thread::yield_now();
            }
            let framed = vec![0xff, 0xd8, 0xff, 0xd9];
            waiters.answer(Ok(framed.clone()));
            assert_eq!(request.join().unwrap(), framed);
        });
    }
}
