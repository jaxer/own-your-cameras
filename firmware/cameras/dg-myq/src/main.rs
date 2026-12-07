//! DG-MYQ daemon and maintenance commands.
use camera_transport::telemetry;
use std::env;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

mod controls;
mod media;
mod mqtt_session;
mod update;

static STOP: AtomicBool = AtomicBool::new(false);

fn required(name: &str) -> io::Result<String> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| io::Error::other(format!("set {name}")))
}

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let check = match (args.next(), args.next(), args.next(), args.next()) {
        (None, None, None, None) => false,
        (Some(command), None, None, None) if command == "check" => true,
        (Some(command), None, None, None) if command == "media-status" => {
            return media::print_state();
        }
        (Some(command), None, None, None) if command == "media-load-dsp" => {
            return media::load_dsp();
        }
        (Some(command), None, None, None) if command == "media-audio-check" => {
            return media::check_audio();
        }
        (Some(command), None, None, None) if command == "media-light-check" => {
            println!("ambient_light_raw={}", media::ambient_light()?);
            return Ok(());
        }
        (Some(command), None, None, None) if command == "media-video-check" => {
            return media::check_video();
        }
        (Some(command), None, None, None) if command == "media-exposure-check" => {
            media::install_stop_handlers()?;
            return media::check_exposure();
        }
        (Some(command), None, None, None) if command == "media-serve" => {
            let (settings, audio) = controls::load();
            return media::serve_media(
                audio,
                controls::VideoSettings::from_settings(&settings),
                settings.get(controls::IR_MODE).unwrap_or_default(),
                None,
            );
        }
        (Some(command), Some(path), None, None) if command == "sha256" => {
            return update::digest(Path::new(&path));
        }
        (Some(command), Some(input), Some(output), None) if command == "unpack" => {
            return update::unpack(Path::new(&input), Path::new(&output));
        }
        _ => {
            return Err(io::Error::other(
                "usage: dg-myq-cam [check | media-status | media-load-dsp | media-video-check | media-exposure-check | media-audio-check | media-light-check | media-serve | sha256 FILE | unpack INPUT OUTPUT]",
            ));
        }
    };
    let mut sampler = telemetry::Sampler::new(telemetry::Proc::default());
    if check {
        if sampler.sample().uptime.is_none() {
            return Err(io::Error::other("kernel uptime is unavailable"));
        }
        println!("dg-myq: stock kernel userspace check passed");
        return Ok(());
    }

    let (settings, audio) = controls::load();
    if env::var_os("RTSP_ADDRESS").is_some() {
        let video = controls::VideoSettings::from_settings(&settings);
        let ir_mode = settings.get(controls::IR_MODE).unwrap_or_default();
        let network = if env::var_os("MQTT_HOST").is_some() {
            let audio = Arc::clone(&audio);
            let run: media::Auxiliary =
                Box::new(move |video| mqtt_session::run(sampler, settings, audio, Some(video)));
            Some(run)
        } else {
            None
        };
        return media::serve_media(audio, video, ir_mode, network);
    }
    media::install_stop_handlers()?;
    mqtt_session::run(sampler, settings, audio, None)
}

fn main() -> std::process::ExitCode {
    if let Err(error) = run() {
        eprintln!("dg-myq: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
