use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    net::{TcpStream, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
        Arc, LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

use evalexpr::{
    Context, ContextWithMutableVariables, HashMapContext, IterateVariablesContext, Node,
};
use log::{error, info, warn};
use regex::Regex;
use serde_json::Value;
use tungstenite::{stream::MaybeTlsStream, Message, WebSocket};

use crate::{
    tracking::response::TrackingResponse,
    utils::{get_current_timestamp, get_current_timestamp_ms},
    vts::{calibration::NeutralPose, requests, responses},
};

#[derive(serde::Serialize, serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct VTSApiResponse<T> {
    api_name: String,
    api_version: String,
    timestamp: u64,
    message_type: String,
    #[serde(rename(deserialize = "requestID"))]
    request_id: String,
    data: T,
}

#[derive(serde::Serialize, serde::Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct VTSApiRequest<'a, T> {
    api_name: &'a str,
    api_version: &'a str,
    #[serde(rename = "requestID")]
    request_id: &'a str,
    message_type: &'a str,
    data: Option<T>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Curve {
    Linear,
    EaseIn,
    EaseOut,
    EaseInOut,
}

impl Default for Curve {
    fn default() -> Self {
        Curve::Linear
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct CalcFn {
    name: String,
    func: String,
    min: f64,
    max: f64,
    default_value: f64,
    #[serde(default)]
    smooth: f64,
    #[serde(default)]
    curve: Curve,
}

struct Processor {
    conf: CalcFn,
    node: Node,
}

impl Processor {
    fn new(conf: &CalcFn, node: Node) -> Processor {
        Processor {
            conf: conf.clone(),
            node,
        }
    }

    fn calc(&self, context: &HashMapContext, last: &mut f64) -> f64 {
        let mut val = self
            .node
            .eval_with_context(context)
            .unwrap()
            .as_float()
            .unwrap()
            .clamp(self.conf.min, self.conf.max);

        if self.conf.curve != Curve::Linear {
            let t = (val - self.conf.min) / (self.conf.max - self.conf.min);

            let o = match self.conf.curve {
                Curve::Linear => t,
                Curve::EaseIn => t * t,
                Curve::EaseOut => t * (2.0 - t),
                Curve::EaseInOut => {
                    let u = t - 0.5;
                    0.5 + 2.0 * u * (1.0 - u.abs())
                }
            };

            val = self.conf.min + o * (self.conf.max - self.conf.min);
        }

        val = val * (1. - self.conf.smooth) + *last * self.conf.smooth;
        *last = val;

        val
    }
}

pub struct VTubeStudioPlugin {
    receiver: Receiver<TrackingResponse>,
    neutral_pose: NeutralPose,
    addr: String,
    transformation_cfg_path: String,
    config_reload_interval: Duration,
    face_search_timeout: u64,

    last_context: LazyLock<Mutex<HashMapContext>>,
    last_context_timestamp: LazyLock<Mutex<u64>>,
}

impl VTubeStudioPlugin {
    const REQUEST_ID: &str = "SandoitchiBridge";
    const VOLUME_REQUEST_ID: &str = "SandoitchiVolume";
    const VTS_API_VERSION: &str = "1.0";
    const AFK_PARAMETERS: [&str; 3] = ["FaceFound", "Wave", "PingPong"];

    pub fn new(
        receiver: Receiver<TrackingResponse>,
        transformation_cfg_path: String,
        config_reload_delay: u64,
        face_search_timeout: u64,
        addr: String,
    ) -> Self {
        let this = Self {
            receiver,
            neutral_pose: NeutralPose::default(),
            addr,
            transformation_cfg_path,
            config_reload_interval: Duration::from_millis(config_reload_delay),
            face_search_timeout,
            last_context: LazyLock::new(|| Mutex::new(HashMapContext::new())),
            last_context_timestamp: LazyLock::new(|| Mutex::new(0)),
        };
        return this;
    }

    pub fn prepare_calibration(
        &mut self,
        path: &std::path::Path,
        capture: bool,
    ) -> std::io::Result<()> {
        self.neutral_pose = NeutralPose::prepare(path, &self.receiver, capture)?;
        Ok(())
    }

    pub fn run(&self, active: Arc<AtomicBool>) {
        while active.load(Ordering::Relaxed) {
            let flag = Arc::clone(&active);

            let websocket = VTubeStudioPlugin::connect(&self.addr);
            self.msg_loop(websocket, flag);
        }
    }

    fn connect(addr: &String) -> WebSocket<MaybeTlsStream<TcpStream>> {
        loop {
            let tgt_addr = if addr == "auto" {
                match VTubeStudioPlugin::discover_vts() {
                    Ok(a) => a,
                    Err(e) => {
                        warn!("{}", e);
                        continue;
                    }
                }
            } else {
                addr.clone()
            };
            match tungstenite::connect(format!("ws://{}", tgt_addr)) {
                Ok((websocket, _responce)) => {
                    info!("Connected to {}", tgt_addr);
                    return websocket;
                }
                Err(error) => {
                    warn!("{}", error);
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn discover_vts() -> Result<String, String> {
        let mut buf = [0; 4096];

        let discovery_socket = match UdpSocket::bind("0.0.0.0:47779") {
            Ok(s) => s,
            Err(e) => return Err(e.to_string()),
        };

        match discovery_socket.set_read_timeout(Some(core::time::Duration::from_secs(3))) {
            Ok(m) => m,
            Err(e) => return Err(e.to_string()),
        };

        let (amt, src) = match discovery_socket.recv_from(&mut buf) {
            Ok(m) => m,
            Err(e) => return Err(e.to_string()),
        };

        let data: VTSApiResponse<responses::Discovery> = match serde_json::from_slice(&buf[..amt]) {
            Ok(d) => d,
            Err(e) => return Err(e.to_string()),
        };

        Ok(format!("{}:{}", src.ip(), data.data.port))
    }

    fn msg_loop(
        &self,
        mut websocket: WebSocket<MaybeTlsStream<TcpStream>>,
        active: Arc<AtomicBool>,
    ) {
        let mut msg_buffer: VecDeque<Message> = VecDeque::new();
        let filename = format!("token.{}", self.addr.replace(":", "_"));
        let mut token: Option<String> = fs::read_to_string(&filename).ok();

        let volume_request = Self::req_volume_msg();
        let vts_status = VTubeStudioPlugin::req_status_msg();
        let (mut precalc_funcs, mut used_timestamps, mut new_params) = self.precalc_cfg();
        let mut last_vals = HashMap::new();

        msg_buffer.push_back(vts_status.clone());
        msg_buffer.append(&mut new_params);

        let mut last_time_config_reloaded = Instant::now();

        let mut poll_volume = Self::uses_volume(&precalc_funcs);
        let mut next_volume_poll = Instant::now();
        let mut volume = 0.0;
        let mut dont_send = false;

        while active.load(Ordering::Relaxed) {
            if !dont_send
                && !self.config_reload_interval.is_zero()
                && last_time_config_reloaded.elapsed() > self.config_reload_interval
            {
                last_time_config_reloaded = Instant::now();

                (precalc_funcs, used_timestamps, new_params) = self.precalc_cfg();

                poll_volume = Self::uses_volume(&precalc_funcs);
                msg_buffer.clear();
                msg_buffer.push_back(vts_status.clone());
                msg_buffer.append(&mut new_params);

                info!("Config reloaded")
            }

            if !dont_send {
                if msg_buffer.is_empty() && poll_volume && Instant::now() >= next_volume_poll {
                    msg_buffer.push_back(volume_request.clone());
                }
                if let Some(msg) = msg_buffer.front() {
                    match websocket.send(msg.clone()) {
                        Ok(_) => {}
                        Err(error) => {
                            warn!("Unable to send msg: {}", error);
                            break; // Reconnect
                        }
                    }
                } else {
                    let tracking_data = self.tracking_msg(
                        &mut precalc_funcs,
                        &mut last_vals,
                        &used_timestamps,
                        volume,
                    );

                    if tracking_data.is_some() {
                        match websocket.send(tracking_data.unwrap()) {
                            Ok(_) => {}
                            Err(error) => {
                                warn!("Unable to send tracking msg: {}", error);
                                break; // Reconnect
                            }
                        }
                    } else {
                        continue;
                    }
                }
            }

            match websocket.read() {
                Ok(msg) => {
                    if msg.is_text() {
                        let msg_value =
                            serde_json::from_str::<Value>(msg.to_text().unwrap()).unwrap();

                        match msg_value["messageType"].as_str() {
                            Some(msg_type) => match msg_type {
                                "ParameterValueResponse" | "APIError"
                                    if msg_value["requestID"] == Self::VOLUME_REQUEST_ID =>
                                {
                                    (volume, next_volume_poll) = Self::volume_response(msg_value);
                                    msg_buffer.pop_front();
                                }
                                "APIError" => {
                                    let err_data = serde_json::from_value::<
                                        VTSApiResponse<responses::APIError>,
                                    >(msg_value)
                                    .unwrap();
                                    // warn!("API error: {:?}", err_data.data);
                                    match err_data.data.error_id {
                                        8 => {
                                            // msg_buffer.push_back(VtsPc::auth(&token));
                                        }
                                        51 => {
                                            // POPUP ON SCREEN

                                            // MAYBE
                                            // DELAY
                                            // msg_buffer.push_back(VtsPc::auth(&token));
                                        }
                                        352 => {
                                            // custom parameter exist
                                            msg_buffer.pop_front();
                                        }
                                        354 => {
                                            // custom parameter is default
                                            msg_buffer.pop_front();
                                        }
                                        450 => {
                                            //No param data was sended
                                        }
                                        _ => error!("Unknown API error: {:?}", err_data.data),
                                    }
                                }
                                "APIStateResponse" => {
                                    let state_data =
                                        serde_json::from_value::<
                                            VTSApiResponse<responses::APIStateResponse>,
                                        >(msg_value)
                                        .unwrap();
                                    msg_buffer.pop_front();
                                    if !state_data.data.current_session_authenticated {
                                        msg_buffer.push_front(VTubeStudioPlugin::auth(&token));
                                    }
                                }
                                "AuthenticationTokenResponse" => {
                                    let token_data =
                                        serde_json::from_value::<
                                            VTSApiResponse<responses::AuthenticationToken>,
                                        >(msg_value)
                                        .unwrap();

                                    let _ =
                                        fs::write(&filename, &token_data.data.authentication_token)
                                            .map_err(|e| error!("Unable to save token: {:?}", e));
                                    token = Some(token_data.data.authentication_token);
                                    info!("Recived Token from VtubeStudio");
                                    msg_buffer.pop_front();
                                    msg_buffer.push_front(VTubeStudioPlugin::auth(&token));
                                }
                                "AuthenticationResponse" => {
                                    let auth_data = serde_json::from_value::<
                                        VTSApiResponse<responses::AuthenticationResponse>,
                                    >(msg_value)
                                    .unwrap();
                                    msg_buffer.pop_front();
                                    if !auth_data.data.authenticated {
                                        token = None;
                                        let _ = fs::remove_file(&filename)
                                            .map_err(|e| error!("Unable to delete token: {:?}", e));
                                        info!("Invalid Token, Requesting new...");
                                        msg_buffer.push_back(VTubeStudioPlugin::auth(&token));
                                    }
                                }
                                "InjectParameterDataResponse" => {}
                                "ParameterCreationResponse" => {
                                    msg_buffer.pop_front();
                                }
                                _ => warn!("Unknown message: {}", msg_value["messageType"]),
                            },
                            None => warn!("No type in responce: {}", msg.to_text().unwrap()),
                        }
                        dont_send = false;
                    } else if msg.is_ping() || msg.is_pong() {
                        dont_send = true;
                        continue;
                    } else {
                        warn!("Non text response: {:?}", msg);
                        continue;
                    }
                }
                Err(error) => {
                    warn!("Unable to read msg: {}", error);
                    break; // Reconnect
                }
            }
        }
    }

    fn calculate_ppw(&self, total_milliseconds: u128, cycle_duration_ms: u64) -> (f64, f64) {
        let milliseconds_in_cycle = total_milliseconds as u64 % cycle_duration_ms;

        let milliseconds = milliseconds_in_cycle as f64;

        let ping_pong = milliseconds / cycle_duration_ms as f64;

        let half_cycle = (cycle_duration_ms as f64) / 2.0;
        let wave = if milliseconds < half_cycle {
            milliseconds / half_cycle
        } else {
            2.0 - (milliseconds / half_cycle)
        };

        return (ping_pong, wave);
    }

    fn insert_cyclic_info(&self, context: &mut HashMapContext, used_timestamps: &HashSet<u64>) {
        let total_milliseconds = get_current_timestamp_ms();
        for v in used_timestamps {
            let (ping_pong, wave) = self.calculate_ppw(total_milliseconds, *v);
            context
                .set_value(format!("PingPong{v}"), ping_pong.into())
                .unwrap();
            context.set_value(format!("Wave{v}"), wave.into()).unwrap();
        }
    }

    fn track_cyclic_info_only(
        &self,
        precalc_funcs: &Vec<Processor>,
        last_vals: &mut HashMap<String, f64>,
        used_timestamps: &HashSet<u64>,
        face_search_timeout: &u64,
        volume: f64,
    ) -> Option<Message> {
        let mut params: Vec<requests::TrackingParam> = Vec::new();
        {
            let mut mutex_context = self.last_context.lock().unwrap();
            if mutex_context.iter_variables().len() == 0 {
                return None;
            }

            let mut face_found = mutex_context
                .get_value("FaceFound")
                .unwrap()
                .as_float()
                .unwrap();
            if face_found == 1.0 {
                let timestamp = self.last_context_timestamp.lock().unwrap();
                let difference = *timestamp as f64 - get_current_timestamp() as f64;
                let timeout = *face_search_timeout as f64;
                if difference > timeout {
                    face_found = 0.0;
                    mutex_context
                        .set_value("FaceFound".into(), face_found.into())
                        .unwrap();
                }
            }
            mutex_context
                .set_value("Volume".into(), volume.into())
                .unwrap();
            self.insert_cyclic_info(&mut mutex_context, used_timestamps);

            let cloned_context = mutex_context.clone();
            for proc in precalc_funcs {
                for parameter in Self::AFK_PARAMETERS {
                    if proc.conf.func.contains(parameter) {
                        let last = last_vals
                            .entry(proc.conf.name.clone())
                            .or_insert(proc.conf.default_value);
                        params.push(requests::TrackingParam {
                            id: proc.conf.name.as_str(),
                            value: proc.calc(&cloned_context, last),
                            weight: Some(1.0),
                        });
                        break;
                    }
                }
            }
        }

        let params_data = requests::InjectParams {
            face_found: false,
            mode: "set",
            parameter_values: params,
        };
        let message_type = "InjectParameterDataRequest";
        let request = VTSApiRequest {
            data: Some(params_data),
            api_name: "VTubeStudioPublicAPI",
            api_version: Self::VTS_API_VERSION,
            request_id: Self::REQUEST_ID,
            message_type,
        };

        let request_string = serde_json::to_string(&request).unwrap();
        Some(Message::text(request_string))
    }

    fn tracking_msg(
        &self,
        precalc_funcs: &mut Vec<Processor>,
        last_vals: &mut HashMap<String, f64>,
        used_timestamps: &HashSet<u64>,
        volume: f64,
    ) -> Option<Message> {
        let mut context = HashMapContext::new();

        let mut binding = self.receiver.try_iter();
        let it = binding.by_ref();

        let raw_data = match it.last() {
            Some(data) => data,
            None => {
                return self.track_cyclic_info_only(
                    precalc_funcs,
                    last_vals,
                    used_timestamps,
                    &self.face_search_timeout,
                    volume,
                );
            }
        };

        self.insert_cyclic_info(&mut context, used_timestamps);

        for v in &raw_data.blend_shapes {
            let value = self.neutral_pose.apply(v);
            context.set_value(v.k.clone(), value.into()).unwrap();
        }

        context.set_value("Volume".into(), volume.into()).unwrap();
        context
            .set_value("HeadPosX".into(), raw_data.position.x.into())
            .unwrap();
        context
            .set_value("HeadPosY".into(), raw_data.position.y.into())
            .unwrap();
        context
            .set_value("HeadPosZ".into(), raw_data.position.z.into())
            .unwrap();

        context
            .set_value("HeadRotX".into(), raw_data.rotation.x.into())
            .unwrap();
        context
            .set_value("HeadRotY".into(), raw_data.rotation.y.into())
            .unwrap();
        context
            .set_value("HeadRotZ".into(), raw_data.rotation.z.into())
            .unwrap();

        context
            .set_value(
                "FaceFound".into(),
                (if raw_data.face_found { 1.0 } else { 0.0 }).into(),
            )
            .unwrap();

        let mut params: Vec<requests::TrackingParam> = Vec::new();

        if raw_data.face_found {
            for proc in precalc_funcs {
                let last = last_vals
                    .entry(proc.conf.name.clone())
                    .or_insert(proc.conf.default_value);
                params.push(requests::TrackingParam {
                    id: proc.conf.name.as_str(),
                    value: proc.calc(&context, last),
                    weight: Some(1.0),
                });
            }
        }

        if params.is_empty() {
            return None;
        }

        {
            let mut mutex_context = self.last_context.lock().unwrap();
            *mutex_context = context;

            let mut timestamp = self.last_context_timestamp.lock().unwrap();
            *timestamp = get_current_timestamp();
        }

        let params_data = requests::InjectParams {
            face_found: raw_data.face_found,
            mode: "set",
            parameter_values: params,
        };
        let message_type = "InjectParameterDataRequest";
        let request = VTSApiRequest {
            data: Some(params_data),
            api_name: "VTubeStudioPublicAPI",
            api_version: Self::VTS_API_VERSION,
            request_id: Self::REQUEST_ID,
            message_type,
        };

        let request_string = serde_json::to_string(&request).unwrap();
        Some(Message::text(request_string))
    }

    fn uses_volume(processors: &[Processor]) -> bool {
        processors.iter().any(|processor| {
            processor
                .node
                .iter_read_variable_identifiers()
                .any(|id| id == "Volume")
        })
    }

    fn volume_response(message: Value) -> (f64, Instant) {
        let (volume, delay) =
            match serde_json::from_value::<VTSApiResponse<responses::ParameterValue>>(message) {
                Ok(response) => (
                    response.data.value.clamp(0.0, 1.0),
                    Duration::from_millis(16),
                ),
                Err(_) => (0.0, Duration::from_secs(2)),
            };
        (volume, Instant::now() + delay)
    }

    fn req_volume_msg() -> Message {
        let request = VTSApiRequest {
            data: Some(requests::ParameterValue {
                name: "VoiceVolume",
            }),
            api_name: "VTubeStudioPublicAPI",
            api_version: Self::VTS_API_VERSION,
            request_id: Self::VOLUME_REQUEST_ID,
            message_type: "ParameterValueRequest",
        };
        Message::text(serde_json::to_string(&request).unwrap())
    }

    fn req_status_msg() -> Message {
        let status_req = VTSApiRequest::<i32> {
            data: None,
            api_name: "VTubeStudioPublicAPI",
            api_version: Self::VTS_API_VERSION,
            request_id: Self::REQUEST_ID,
            message_type: "APIStateRequest",
        };

        let status_req_msg = serde_json::to_string(&status_req).unwrap();
        info!("Requesing status of VtubeStudio");
        Message::text(status_req_msg)
    }

    fn auth(token: &Option<String>) -> Message {
        if token.is_some() {
            let tk = token.clone().unwrap();

            let auth_token = requests::Auth {
                plugin_name: "SandoitchiBridge",
                plugin_developer: "An1by",
                authentication_token: tk.as_str(),
            };

            let auth_req = VTSApiRequest {
                data: Some(auth_token),
                api_name: "VTubeStudioPublicAPI",
                api_version: Self::VTS_API_VERSION,
                request_id: Self::REQUEST_ID,
                message_type: "AuthenticationRequest",
            };

            let auth_req_msg = serde_json::to_string(&auth_req).unwrap();

            info!("Authentication Request to VtubeStudio");
            return Message::text(auth_req_msg);
        }

        let auth_data = requests::AuthToken {
            plugin_name: "SandoitchiBridge",
            plugin_developer: "An1by",
            plugin_icon: None,
        };

        let token_req = VTSApiRequest {
            data: Some(auth_data),
            api_name: "VTubeStudioPublicAPI",
            api_version: Self::VTS_API_VERSION,
            request_id: Self::REQUEST_ID,
            message_type: "AuthenticationTokenRequest",
        };

        let token_req_msg = serde_json::to_string(&token_req).unwrap();

        info!("Authentication Token Request: Please accept PopUp in VtubeStudio");
        Message::text(token_req_msg)
    }

    fn extract_wave_pingpong_numbers(&self, input: &str) -> HashSet<u64> {
        let re = Regex::new(r"(Wave|PingPong)(\d+)").unwrap();

        re.captures_iter(input)
            .filter_map(|caps| caps.get(2)?.as_str().parse::<u64>().ok())
            .collect()
    }

    fn precalc_cfg(&self) -> (Vec<Processor>, HashSet<u64>, VecDeque<Message>) {
        info!(
            "Loadling tranformation config: {}",
            &self.transformation_cfg_path
        );

        let def_params = [
            String::from("FacePositionX"),
            String::from("FacePositionY"),
            String::from("FacePositionZ"),
            String::from("FaceAngleX"),
            String::from("FaceAngleY"),
            String::from("FaceAngleZ"),
            String::from("MouthSmile"),
            String::from("MouthOpen"),
            String::from("Brows"),
            String::from("TongueOut"),
            String::from("EyeOpenLeft"),
            String::from("EyeOpenRight"),
            String::from("EyeLeftX"),
            String::from("EyeLeftY"),
            String::from("EyeRightX"),
            String::from("EyeRightY"),
            String::from("CheekPuff"),
            String::from("FaceAngry"),
            String::from("BrowLeftY"),
            String::from("BrowRightY"),
            String::from("MouthX"),
            String::from("VoiceFrequencyPlusMouthSmile"),
        ];

        let mut new_params: VecDeque<Message> = VecDeque::new();
        let config = fs::read_to_string(&self.transformation_cfg_path).unwrap();
        let calc_fns: Vec<CalcFn> = serde_json::from_str(&config[..]).unwrap();

        let mut timestamps = HashSet::new();
        let mut precalc_fns: Vec<_> = Vec::new();
        for func in calc_fns.into_iter() {
            let name: &String = &func.name;

            info!("Loading parameter: {}", &name);
            if !def_params.contains(&name) {
                let param_data = requests::ParameterCreation {
                    parameter_name: name.clone(),
                    explanation: "Custom Sandoitchi Bridge param".to_string(),
                    min: func.min,
                    max: func.max,
                    default_value: func.default_value,
                };

                let param_req = VTSApiRequest {
                    data: Some(param_data),
                    api_name: "VTubeStudioPublicAPI",
                    api_version: Self::VTS_API_VERSION,
                    request_id: Self::REQUEST_ID,
                    message_type: "ParameterCreationRequest",
                };

                let param_req_msg = serde_json::to_string(&param_req).unwrap();

                new_params.push_back(Message::text(param_req_msg));
            }

            let local_timestamps = self.extract_wave_pingpong_numbers(&func.func);
            timestamps = timestamps.union(&local_timestamps).cloned().collect();

            let node = match evalexpr::build_operator_tree(&func.func[..]) {
                Ok(calc) => calc,
                Err(error) => {
                    error!(
                        "Unable to read cfg (probably error or typo in function): {}",
                        error
                    );
                    panic!()
                }
            };

            precalc_fns.push(Processor::new(&func, node));
        }

        info!("Tranformation config loaded");
        (precalc_fns, timestamps, new_params)
    }
}
