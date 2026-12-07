use crate::{STOP, controls, media, required};
use camera_transport::{mqtt, telemetry};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::env;
use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

const CONTROL_POLL: Duration = Duration::from_millis(100);

const AMBIENT_LIGHT: telemetry::Sensor = telemetry::Sensor {
    id: "ambient_light_raw",
    name: "Ambient light (raw)",
    unit: None,
    device_class: None,
    icon: Some("mdi:brightness-6"),
    deadband: telemetry::Deadband::Absolute(8.0),
    decimals: 0,
    enabled_by_default: false,
};
const ISP_LUMA: &str = "isp_luma";

struct Diagnostics;

struct PendingVideoChange {
    slot: u16,
    value: i32,
    reply: Receiver<io::Result<()>>,
}

#[derive(Default)]
struct VideoChanges {
    desired: VecDeque<(u16, i32)>,
    pending: Option<PendingVideoChange>,
}

impl VideoChanges {
    fn queue(&mut self, slot: u16, value: i32) {
        if let Some((_, queued)) = self.desired.iter_mut().find(|(axis, _)| *axis == slot) {
            *queued = value;
        } else {
            self.desired.push_back((slot, value));
        }
    }

    fn poll(
        &mut self,
        settings: &mut controls::Settings,
        publisher: &mqtt::Publisher,
        video: Option<&media::VideoControls>,
        started: Instant,
    ) {
        if let Some(PendingVideoChange { slot, value, reply }) = &self.pending {
            let result = match reply.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(Err(controls::video_unavailable())),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                finish_setting(
                    settings,
                    publisher,
                    *slot,
                    result.map(|()| *value),
                    started.elapsed(),
                );
                self.pending = None;
            }
        }
        while self.pending.is_none()
            && let Some((slot, value)) = self.desired.pop_front()
        {
            // Resending a saved picture value can recover from a rejected boot restore.
            let result = if settings.get(slot) == Some(value)
                && !controls::VideoChange::is_picture(slot)
            {
                Ok(value)
            } else {
                let change = controls::VideoChange::from_setting(settings, slot, value);
                match controls::request_video_change(video.map(|video| &video.updates), change) {
                    Ok(reply) => {
                        self.pending = Some(PendingVideoChange { slot, value, reply });
                        break;
                    }
                    Err(error) => Err(error),
                }
            };
            finish_setting(settings, publisher, slot, result, started.elapsed());
        }
    }

    fn finish(
        self,
        settings: &mut controls::Settings,
        publisher: &mqtt::Publisher,
        started: Instant,
    ) {
        if let Some(PendingVideoChange { slot, value, reply }) = self.pending {
            // Any in-flight capture finishes or drops the request before joining this worker.
            let result = reply
                .recv()
                .unwrap_or_else(|_| Err(controls::video_unavailable()));
            finish_setting(
                settings,
                publisher,
                slot,
                result.map(|()| value),
                started.elapsed(),
            );
        }
    }
}

impl mqtt::Parser for Diagnostics {
    type App = Infallible;

    fn parse(&self, _: &str, _: &str) -> Result<Option<mqtt::Command<Self::App>>, String> {
        Ok(None)
    }
}

pub(super) fn run(
    mut sampler: telemetry::Sampler<telemetry::Proc>,
    mut settings: controls::Settings,
    audio: Arc<controls::AudioLevels>,
    video: Option<media::VideoControls>,
) -> io::Result<()> {
    let readings = sampler.sample();
    if readings.uptime.is_none() {
        return Err(io::Error::other("kernel uptime is unavailable"));
    }
    let node = required("CAMERA_ID")?;
    let broker_address: Ipv4Addr = required("MQTT_HOST")?
        .parse()
        .map_err(|_| io::Error::other("set MQTT_HOST to an IPv4 address"))?;
    if !broker_address.is_private() && !broker_address.is_loopback() {
        return Err(io::Error::other("MQTT_HOST must be a private IPv4 address"));
    }
    let broker = mqtt::Broker {
        host: broker_address.to_string(),
        port: env::var("MQTT_PORT")
            .unwrap_or_else(|_| "1883".into())
            .parse()
            .map_err(|_| io::Error::other("invalid MQTT_PORT"))?,
        username: env::var("MQTT_USERNAME").unwrap_or_default(),
        password: env::var("MQTT_PASSWORD").unwrap_or_default(),
    };
    let sensors: Vec<_> = readings
        .entries()
        .into_iter()
        .filter(|(id, _)| *id != "temperature")
        .filter_map(|(id, _)| telemetry::sensor_by_id(id).copied())
        .chain(cfg!(all(target_os = "linux", target_arch = "arm")).then_some(AMBIENT_LIGHT))
        .chain(
            telemetry::sensor_by_id(ISP_LUMA)
                .filter(|_| cfg!(all(target_os = "linux", target_arch = "arm")))
                .copied(),
        )
        .collect();
    let mut config = mqtt::Config::new(
        broker,
        &node,
        format!("camera/{node}"),
        mqtt::Device {
            name: env::var("CAMERA_NAME").unwrap_or_else(|_| node.clone()),
            manufacturer: "Digoo".into(),
            model: "DG-MYQ".into(),
            sw_version: Some(env!("CARGO_PKG_VERSION").into()),
        },
        sensors
            .iter()
            .map(telemetry::Sensor::entity)
            .chain(controls::SPECS.iter().map(|spec| spec.entity()))
            .collect(),
    );
    config.stop_on_disconnect = false;
    let (publisher, commands, worker) = mqtt::channel(config, Diagnostics)?;
    let started = Instant::now();
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    let mut infrared = media::InfraredController::start(
        media::IrMode::from_setting(settings.get(controls::IR_MODE).unwrap_or_default()),
        started,
    );
    for (id, value) in settings.states() {
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        if id == "ir_mode" && infrared.night().is_none() {
            publisher.state(id, "None")?;
            continue;
        }
        publisher.state(id, value)?;
    }
    let network = std::thread::Builder::new()
        .name("mqtt".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            worker.run_restarting(&STOP, mqtt::Hooks::default(), Duration::from_secs(5));
        })?;
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    if let Some(video) = &video {
        video.infrared.update(infrared.night());
    }
    let mut reporter = telemetry::Reporter::new(&sensors);
    let publish = |reporter: &mut telemetry::Reporter,
                   readings: telemetry::Readings,
                   ambient: Option<u16>| {
        let entries = readings
            .entries()
            .into_iter()
            .chain(std::iter::once((AMBIENT_LIGHT.id, ambient.map(f64::from))))
            .chain(std::iter::once((
                ISP_LUMA,
                video
                    .as_ref()
                    .and_then(|video| video.scene.luma(Instant::now()))
                    .map(f64::from),
            )));
        for (id, value) in entries {
            if let Some(payload) = reporter.offer(id, value, started.elapsed())
                && let Err(error) = publisher.state(id, payload)
            {
                eprintln!("dg-myq: telemetry: {error}");
            }
        }
    };
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    let ambient = infrared.ambient_light();
    #[cfg(not(all(target_os = "linux", target_arch = "arm")))]
    let ambient = None;
    publish(&mut reporter, readings, ambient);
    let mut next_sample = Instant::now() + telemetry::SAMPLE_EVERY;
    let mut video_changes = VideoChanges::default();
    while !STOP.load(Ordering::Relaxed) {
        video_changes.poll(&mut settings, &publisher, video.as_ref(), started);
        let wait = CONTROL_POLL;
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        let wait = infrared.poll_in(Instant::now(), wait);
        let command = commands.recv_timeout(wait);
        if STOP.load(Ordering::Relaxed) {
            break;
        }
        match command {
            Ok(item) => {
                if let mqtt::Command::Setting { slot, value } = item.command
                    && let Some(spec) = settings.spec(slot)
                    && spec.valid(value)
                {
                    match slot {
                        #[cfg(all(target_os = "linux", target_arch = "arm"))]
                        controls::IR_MODE => {
                            let mode = media::IrMode::from_setting(value);
                            let now = Instant::now();
                            match infrared.set_mode(mode, now) {
                                Ok(()) => finish_setting(
                                    &mut settings,
                                    &publisher,
                                    slot,
                                    Ok(value),
                                    started.elapsed(),
                                ),
                                Err(error) => report_infrared_error(&publisher, error),
                            }
                        }
                        _ if controls::VideoChange::is_slot(slot) => {
                            video_changes.queue(slot, value);
                        }
                        _ => {
                            audio.apply(slot, value);
                            finish_setting(
                                &mut settings,
                                &publisher,
                                slot,
                                Ok(value),
                                started.elapsed(),
                            );
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        if STOP.load(Ordering::Relaxed) {
            break;
        }
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        match infrared.poll(now, video.as_ref().and_then(|video| video.scene.light(now))) {
            Ok(true) => {
                if let (Some(spec), Some(value)) = (
                    settings.spec(controls::IR_MODE),
                    settings.get(controls::IR_MODE),
                ) && let Err(error) = publisher.state(spec.key, spec.render(value))
                {
                    eprintln!("dg-myq: IR filter and light state: {error}");
                }
            }
            Ok(false) => {}
            Err(error) => report_infrared_error(&publisher, error),
        }
        #[cfg(all(target_os = "linux", target_arch = "arm"))]
        if let Some(video) = &video {
            video.infrared.update(infrared.night());
        }
        if now >= next_sample {
            #[cfg(all(target_os = "linux", target_arch = "arm"))]
            let ambient = infrared.ambient_light();
            #[cfg(not(all(target_os = "linux", target_arch = "arm")))]
            let ambient = None;
            publish(&mut reporter, sampler.sample(), ambient);
            next_sample = now + telemetry::SAMPLE_EVERY;
        }
        if let Err(error) = settings.tick(now.saturating_duration_since(started)) {
            eprintln!("dg-myq: save settings: {error}");
        }
    }
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    if let Some(video) = &video {
        video.infrared.update(None);
    }
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    drop(infrared);
    video_changes.finish(&mut settings, &publisher, started);
    let persisted = settings.flush();
    let network = network
        .join()
        .map_err(|_| io::Error::other("MQTT worker panicked"));
    persisted.and(network)
}

#[cfg(all(target_os = "linux", target_arch = "arm"))]
fn report_infrared_error(publisher: &mqtt::Publisher, error: io::Error) {
    eprintln!("dg-myq: IR filter and light: {error}");
    if let Err(error) = publisher.state("ir_mode", "None") {
        eprintln!("dg-myq: IR filter and light state: {error}");
    }
}

fn finish_setting(
    settings: &mut controls::Settings,
    publisher: &mqtt::Publisher,
    slot: u16,
    result: io::Result<i32>,
    now: Duration,
) {
    let Some(spec) = settings.spec(slot) else {
        return;
    };
    match result {
        Ok(value) => {
            if let Err(error) = settings.put(slot, value, now) {
                eprintln!("dg-myq: settings: {error}");
            }
        }
        Err(error) => eprintln!("dg-myq: {}: {error}", spec.key),
    }
    if let Some(value) = settings.get(slot)
        && let Err(error) = publisher.state(spec.key, spec.render(value))
    {
        eprintln!("dg-myq: settings state: {error}");
    }
}
