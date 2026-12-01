use std::{
    sync::{
        atomic::AtomicBool,
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread,
};

use clap::Parser;
use sandoitchi_bridge_service::{
    tracking::{
        client::{TrackingClient, TrackingClientType},
        ifacialmocap::IFacialMocapTrackingClinet,
        response::TrackingResponse,
        vtubestudio::VTubeStudioTrackingClient,
    },
    vts::plugin::VTubeStudioPlugin,
};

fn parse_tracking_client_type(input: &str) -> Result<TrackingClientType, String> {
    match input.to_lowercase().as_str() {
        "vts" | "vtubestudio" => Ok(TrackingClientType::VTubeStudio),
        "ifm" | "ifacialmocap" => Ok(TrackingClientType::IFacialMocap),
        _ => Err(format!("Invalid tracking client type: {}", input)),
    }
}

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    #[arg(short, long, help = "Path to JSON config with transformations")]
    config: String,
    #[arg(short, long, help = "Phone IP address")]
    phone_ip: String,
    #[arg(
        short,
        long,
        value_parser = parse_tracking_client_type,
        help = "Tracking application type"
    )]
    tracking_client: TrackingClientType,
    #[arg(
        short,
        long,
        default_value_t = 3000,
        hide_default_value = true,
        help = "The time in milliseconds to wait before changing FaceFound to 0. Default: 3000"
    )]
    face_search_timeout: u64,
    #[arg(
        short = 'd',
        long,
        default_value_t = 0,
        hide_default_value = true,
        help = "Optional delay for config reloading in milliseconds. Default: 0 (disabled)"
    )]
    config_reload_delay: u64,
    #[arg(
        short = 's',
        long,
        default_value = "localhost:8001",
        hide_default_value = true,
        help = "VTube Studio address to use. Default: localhost:8001"
    )]
    vts_addr: String,
    #[arg(
        short = 'b',
        long,
        hide_default_value = true,
        help = "Bind address for receiving connections"
    )]
    bind: Option<String>,
    #[arg(
        long,
        help = "Capture and save a new neutral pose for this tracking source"
    )]
    calibrate: bool,
}

fn main() {
    env_logger::init();

    let args = Args::parse();

    println!("Github: https://github.com/an1by/SandoitchiBridge");

    let active_flag = Arc::new(AtomicBool::new(true));
    let active_flag_clone = Arc::clone(&active_flag);

    let (sender, receiver): (Sender<TrackingResponse>, Receiver<TrackingResponse>) =
        mpsc::channel();

    let calibration_path = std::path::Path::new(&args.config)
        .with_file_name(format!("calibration.{}.json", args.tracking_client));
    let pctr_handler = thread::spawn(move || {
        let mut plugin = VTubeStudioPlugin::new(
            receiver,
            args.config,
            args.config_reload_delay,
            args.face_search_timeout,
            args.vts_addr,
        );
        if let Err(e) = plugin.prepare_calibration(&calibration_path, args.calibrate) {
            eprintln!("{e}");
            return;
        }
        plugin.run(active_flag);
    });

    let function: fn(
        ip: String,
        bind: Option<&str>,
        sender: Sender<TrackingResponse>,
        active: Arc<AtomicBool>,
    );
    match args.tracking_client {
        TrackingClientType::VTubeStudio => function = VTubeStudioTrackingClient::run,
        TrackingClientType::IFacialMocap => function = IFacialMocapTrackingClinet::run,
    }
    let phonetr_handler = thread::spawn(move || {
        function(
            args.phone_ip,
            args.bind.as_deref(),
            sender,
            active_flag_clone,
        )
    });

    let _ = pctr_handler.join();
    let _ = phonetr_handler.join();
}
