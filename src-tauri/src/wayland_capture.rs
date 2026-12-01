use crate::{lighting, protocol::Rgb, settings::Settings};
use pipewire::{
    channel,
    context::ContextRc,
    keys::{MEDIA_CATEGORY, MEDIA_ROLE, MEDIA_TYPE},
    main_loop::MainLoopRc,
    properties,
    spa::{
        param::{
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFormat, VideoInfoRaw},
            ParamType,
        },
        pod::{self, serialize::PodSerializer, Pod},
        utils::{Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{StreamFlags, StreamRc},
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::{
    collections::HashMap,
    io::Cursor,
    os::fd::OwnedFd,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{DeserializeDict, OwnedObjectPath, OwnedValue, Type, Value},
    Message,
};

static REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[derive(DeserializeDict, Type, Debug)]
#[zvariant(signature = "dict")]
struct CreateSessionResponse {
    session_handle: String,
}

#[derive(DeserializeDict, Type, Debug)]
#[zvariant(signature = "dict")]
#[allow(dead_code)]
struct StreamInfo {
    id: Option<String>,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    source_type: Option<u32>,
    mapping_id: Option<String>,
}

#[derive(DeserializeDict, Type, Debug)]
#[zvariant(signature = "dict")]
struct StartResponse {
    streams: Vec<(u32, StreamInfo)>,
    restore_token: Option<String>,
}

#[derive(Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRestoreToken {
    token: String,
}

struct Frame {
    width: u32,
    height: u32,
    stride: usize,
    bgra: bool,
    pixels: Vec<u8>,
    updated: Instant,
}

#[derive(Default)]
struct SharedFrame {
    frame: Option<Frame>,
    error: Option<String>,
}

struct PipeWireData {
    format: VideoInfoRaw,
    frame: Arc<Mutex<SharedFrame>>,
    ready: Option<SyncSender<Result<(), String>>>,
}

pub struct WaylandCapture {
    connection: Connection,
    session: Option<OwnedObjectPath>,
    frames: Arc<Mutex<SharedFrame>>,
    stop: channel::Sender<()>,
    worker: Option<JoinHandle<Result<(), String>>>,
}

impl WaylandCapture {
    pub fn start(settings_path: &Path) -> Result<Self, String> {
        let restore_path = settings_path.with_file_name("wayland-restore-token.json");
        let restore_token = read_restore_token(&restore_path)?;
        let (connection, session, node_id, fd, new_restore_token) =
            open_portal_stream(restore_token.as_deref())?;
        if let Some(token) = new_restore_token {
            if let Err(error) =
                crate::settings::save_json(&StoredRestoreToken { token }, &restore_path)
            {
                if let Err(close_error) = close_portal_session(&connection, &session) {
                    return Err(format!("Screen sharing started, but its permission could not be remembered: {error}; also failed to close the portal session: {close_error}"));
                }
                return Err(format!(
                    "Screen sharing started, but its permission could not be remembered: {error}"
                ));
            }
        }
        let frames = Arc::new(Mutex::new(SharedFrame::default()));
        let (stop, stop_receiver) = channel::channel();
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let worker_frames = frames.clone();
        let error_frames = frames.clone();
        let worker = match thread::Builder::new()
            .name("wayland-screen-capture".into())
            .spawn(move || {
                let result = run_pipewire(
                    fd,
                    node_id,
                    worker_frames,
                    ready_sender.clone(),
                    stop_receiver,
                );
                if let Err(error) = &result {
                    if let Ok(mut shared) = error_frames.lock() {
                        shared.error = Some(error.clone());
                    }
                    let _ = ready_sender.try_send(Err(error.clone()));
                }
                result
            }) {
            Ok(worker) => worker,
            Err(error) => {
                if let Err(close_error) = close_portal_session(&connection, &session) {
                    return Err(format!("Unable to start Wayland screen capture: {error}; also failed to close the portal session: {close_error}"));
                }
                return Err(format!("Unable to start Wayland screen capture: {error}"));
            }
        };

        match ready_receiver.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self {
                connection,
                session: Some(session),
                frames,
                stop,
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                let _ = stop.send(());
                let _ = worker.join();
                if let Err(close_error) = close_portal_session(&connection, &session) {
                    return Err(format!(
                        "{error}; also failed to close the portal session: {close_error}"
                    ));
                }
                Err(error)
            }
            Err(_) => {
                let _ = stop.send(());
                let _ = worker.join();
                if let Err(error) = close_portal_session(&connection, &session) {
                    return Err(format!("No frames arrived from the Wayland screen-share stream, and the portal session could not be closed: {error}"));
                }
                Err("No frames arrived from the Wayland screen-share stream. Check the desktop portal and PipeWire, then retry.".into())
            }
        }
    }

    pub fn dimensions(&self) -> Result<(u32, u32), String> {
        let shared = self
            .frames
            .lock()
            .map_err(|_| "Wayland screen capture state is unavailable")?;
        let frame = shared
            .frame
            .as_ref()
            .ok_or("Waiting for the first Wayland screen-share frame")?;
        Ok((frame.width, frame.height))
    }

    pub fn colors(
        &self,
        settings: &Settings,
        source: &crate::capture_source::Source,
        crop: &mut lighting::Crop,
    ) -> Result<(Vec<Rgb>, (u32, u32)), String> {
        let shared = self
            .frames
            .lock()
            .map_err(|_| "Wayland screen capture state is unavailable")?;
        if let Some(error) = &shared.error {
            return Err(error.clone());
        }
        let frame = shared
            .frame
            .as_ref()
            .ok_or("Waiting for the first Wayland screen-share frame")?;
        if frame.updated.elapsed() > Duration::from_secs(3) {
            return Err("The Wayland screen-share stream stopped. Retry screen sync to share the display again.".into());
        }
        if u64::from(frame.width) * u64::from(frame.height) > 40_000_000 {
            return Err("Wayland screen exceeds the 40 megapixel capture limit".into());
        }

        sample_frame(frame, settings, source, crop)
    }

    fn shutdown(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(session) = self.session.take() {
            if let Err(error) = close_portal_session(&self.connection, &session) {
                eprintln!("Failed to close the Wayland screen-share portal session: {error}");
            }
        }
    }
}

fn read_restore_token(path: &Path) -> Result<Option<String>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Unable to read the saved Wayland screen-share permission: {error}"
            ))
        }
    };
    let stored: StoredRestoreToken = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Saved Wayland screen-share permission is invalid: {error}"))?;
    if stored.token.is_empty() || stored.token.len() > 4096 {
        return Err("Saved Wayland screen-share permission has an invalid token".into());
    }
    Ok(Some(stored.token))
}

impl Drop for WaylandCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn sample_frame(
    frame: &Frame,
    settings: &Settings,
    source: &crate::capture_source::Source,
    crop: &mut lighting::Crop,
) -> Result<(Vec<Rgb>, (u32, u32)), String> {
    let aspect = frame.width as f32 / frame.height.max(1) as f32;
    let (x, y, width, height) = source.rectangle(frame.width, frame.height)?;
    let colors = if x == 0 && y == 0 && width == frame.width && height == frame.height {
        lighting::sample_geometry(
            &frame.pixels,
            (frame.width, frame.height, frame.stride, frame.bgra),
            settings,
            crop,
            aspect,
        )
    } else {
        let stride = width as usize * 4;
        let mut pixels = vec![0; stride * height as usize];
        for row in 0..height as usize {
            let from = (y as usize + row) * frame.stride + x as usize * 4;
            let to = row * stride;
            pixels[to..to + stride].copy_from_slice(&frame.pixels[from..from + stride]);
        }
        lighting::sample_geometry(
            &pixels,
            (width, height, stride, frame.bgra),
            settings,
            crop,
            aspect,
        )
    };
    Ok((colors, (frame.width, frame.height)))
}

fn request_path(connection: &Connection, token: &str) -> Result<String, String> {
    let sender = connection
        .unique_name()
        .ok_or("Unable to identify the desktop portal connection")?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{token}"
    ))
}

fn next_token() -> String {
    format!(
        "dynamiclight_{}_{}",
        std::process::id(),
        REQUEST_ID.fetch_add(1, Ordering::Relaxed)
    )
}

fn response<T: DeserializeOwned + Type>(
    signals: &mut impl Iterator<Item = Message>,
    action: &str,
) -> Result<T, String> {
    let message = signals
        .next()
        .ok_or_else(|| format!("{action} received no response from the desktop portal"))?;
    let (status, result): (u32, T) = message
        .body()
        .deserialize()
        .map_err(|error| format!("{action} response could not be read: {error}"))?;
    if status != 0 {
        return Err(if status == 1 {
            format!("{action} was cancelled")
        } else {
            format!("{action} was denied by the desktop portal")
        });
    }
    Ok(result)
}

fn open_portal_stream(
    restore_token: Option<&str>,
) -> Result<(Connection, OwnedObjectPath, u32, OwnedFd, Option<String>), String> {
    let connection = Connection::session()
        .map_err(|error| format!("The Wayland desktop portal is unavailable: {error}"))?;
    let portal = Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )
    .map_err(|error| format!("The desktop screen-share portal is unavailable: {error}"))?;

    let create_token = next_token();
    let create_path = request_path(&connection, &create_token)?;
    let create_request = Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        create_path.as_str(),
        "org.freedesktop.portal.Request",
    )
    .map_err(|error| error.to_string())?;
    let mut create_signals = create_request
        .receive_signal("Response")
        .map_err(|error| error.to_string())?;
    let session_token = next_token();
    let mut create_options = HashMap::new();
    create_options.insert("handle_token", Value::from(create_token.as_str()));
    create_options.insert("session_handle_token", Value::from(session_token.as_str()));
    portal
        .call_method("CreateSession", &create_options)
        .map_err(|error| format!("Unable to create a Wayland screen-share session: {error}"))?;
    let created: CreateSessionResponse =
        response(&mut create_signals, "Creating a screen-share session")?;
    let session = OwnedObjectPath::try_from(created.session_handle)
        .map_err(|error| format!("The desktop portal returned an invalid session path: {error}"))?;

    let (node_id, fd, restore_token) =
        match start_portal_session(&connection, &portal, &session, restore_token) {
            Ok(stream) => stream,
            Err(error) => {
                if let Err(close_error) = close_portal_session(&connection, &session) {
                    return Err(format!(
                        "{error}; also failed to close the portal session: {close_error}"
                    ));
                }
                return Err(error);
            }
        };
    Ok((connection, session, node_id, fd, restore_token))
}

fn start_portal_session(
    connection: &Connection,
    portal: &Proxy<'_>,
    session: &OwnedObjectPath,
    restore_token: Option<&str>,
) -> Result<(u32, OwnedFd, Option<String>), String> {
    let select_token = next_token();
    let select_path = request_path(connection, &select_token)?;
    let select_request = Proxy::new(
        connection,
        "org.freedesktop.portal.Desktop",
        select_path.as_str(),
        "org.freedesktop.portal.Request",
    )
    .map_err(|error| error.to_string())?;
    let mut select_signals = select_request
        .receive_signal("Response")
        .map_err(|error| error.to_string())?;
    let mut select_options = HashMap::new();
    select_options.insert("handle_token", Value::from(select_token.as_str()));
    select_options.insert("types", Value::from(1_u32));
    select_options.insert("multiple", Value::from(false));
    select_options.insert("cursor_mode", Value::from(1_u32));
    select_options.insert("persist_mode", Value::from(2_u32));
    if let Some(restore_token) = restore_token {
        select_options.insert("restore_token", Value::from(restore_token));
    }
    portal
        .call_method("SelectSources", &(&session, select_options))
        .map_err(|error| format!("Unable to prepare the Wayland screen-share source: {error}"))?;
    let _: HashMap<String, OwnedValue> =
        response(&mut select_signals, "Selecting a screen-share source")?;

    let start_token = next_token();
    let start_path = request_path(connection, &start_token)?;
    let start_request = Proxy::new(
        connection,
        "org.freedesktop.portal.Desktop",
        start_path.as_str(),
        "org.freedesktop.portal.Request",
    )
    .map_err(|error| error.to_string())?;
    let mut start_signals = start_request
        .receive_signal("Response")
        .map_err(|error| error.to_string())?;
    let mut start_options = HashMap::new();
    start_options.insert("handle_token", Value::from(start_token.as_str()));
    portal
        .call_method("Start", &(&session, "", start_options))
        .map_err(|error| format!("Unable to start the Wayland screen-share stream: {error}"))?;
    let started: StartResponse = response(&mut start_signals, "Starting screen sharing")?;
    if started
        .restore_token
        .as_ref()
        .is_some_and(|token| token.is_empty() || token.len() > 4096)
    {
        return Err("The screen-share portal returned an invalid permission token".into());
    }
    let node_id = started
        .streams
        .first()
        .map(|(node_id, _)| *node_id)
        .ok_or("The screen-share portal did not return a display stream")?;

    let empty_options: HashMap<&str, Value<'_>> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = portal
        .call("OpenPipeWireRemote", &(&session, empty_options))
        .map_err(|error| {
            format!("Unable to connect to the screen-share PipeWire stream: {error}")
        })?;
    let fd: OwnedFd = fd.into();
    Ok((node_id, fd, started.restore_token))
}

fn close_portal_session(connection: &Connection, session: &OwnedObjectPath) -> Result<(), String> {
    let proxy = Proxy::new(
        connection,
        "org.freedesktop.portal.Desktop",
        session.as_str(),
        "org.freedesktop.portal.Session",
    )
    .map_err(|error| error.to_string())?;
    proxy
        .call_method("Close", &())
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn run_pipewire(
    fd: OwnedFd,
    node_id: u32,
    frames: Arc<Mutex<SharedFrame>>,
    ready: SyncSender<Result<(), String>>,
    stop_receiver: channel::Receiver<()>,
) -> Result<(), String> {
    pipewire::init();
    let main_loop = MainLoopRc::new(None).map_err(|error| error.to_string())?;
    let context = ContextRc::new(&main_loop, None).map_err(|error| error.to_string())?;
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|error| format!("Unable to connect to PipeWire: {error}"))?;
    let stream = StreamRc::new(
        core,
        "DynamicLight screen sync",
        properties::properties! {
            *MEDIA_TYPE => "Video",
            *MEDIA_CATEGORY => "Capture",
            *MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|error| error.to_string())?;

    let data = PipeWireData {
        format: Default::default(),
        frame: frames.clone(),
        ready: Some(ready),
    };
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .param_changed(|_, user_data, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let (media_type, media_subtype) = match format_utils::parse_format(param) {
                Ok(format) => format,
                Err(error) => {
                    set_capture_error(
                        &user_data.frame,
                        format!("Invalid PipeWire video format: {error}"),
                    );
                    return;
                }
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            if let Err(error) = user_data.format.parse(param) {
                set_capture_error(
                    &user_data.frame,
                    format!("Unable to read PipeWire video format: {error}"),
                );
            }
        })
        .process(|stream, user_data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let width = user_data.format.size().width;
            let height = user_data.format.size().height;
            let stride = data.chunk().stride();
            if width == 0 || height == 0 || stride <= 0 {
                set_capture_error(
                    &user_data.frame,
                    "PipeWire returned invalid frame dimensions".into(),
                );
                return;
            }
            let width_bytes = width as usize * 4;
            let stride = stride as usize;
            let Some(required) = stride.checked_mul(height as usize) else {
                set_capture_error(&user_data.frame, "PipeWire frame size overflow".into());
                return;
            };
            if stride < width_bytes || u64::from(width) * u64::from(height) > 40_000_000 {
                set_capture_error(
                    &user_data.frame,
                    "PipeWire frame exceeds supported dimensions".into(),
                );
                return;
            }
            let chunk_size = data.chunk().size() as usize;
            let Some(bytes) = data.data() else {
                return;
            };
            if chunk_size < required || bytes.len() < required {
                set_capture_error(
                    &user_data.frame,
                    "PipeWire returned an incomplete video frame".into(),
                );
                return;
            }
            let bgra = match user_data.format.format() {
                VideoFormat::RGBx | VideoFormat::RGBA => false,
                VideoFormat::BGRx | VideoFormat::BGRA => true,
                format => {
                    set_capture_error(
                        &user_data.frame,
                        format!("Unsupported PipeWire pixel format: {format:?}"),
                    );
                    return;
                }
            };
            let frame = Frame {
                width,
                height,
                stride,
                bgra,
                pixels: bytes[..required].to_vec(),
                updated: Instant::now(),
            };
            let Ok(mut shared) = user_data.frame.lock() else {
                return;
            };
            shared.frame = Some(frame);
            if let Some(ready) = user_data.ready.take() {
                let _ = ready.send(Ok(()));
            }
        })
        .register()
        .map_err(|error| format!("Unable to register PipeWire screen capture: {error}"))?;

    let format = pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::RGBx,
            VideoFormat::BGRA,
            VideoFormat::RGBA
        ),
        pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 30, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 60, denom: 1 }
        ),
    );
    let bytes = PodSerializer::serialize(Cursor::new(Vec::new()), &pod::Value::Object(format))
        .map_err(|error| format!("Unable to prepare PipeWire video formats: {error}"))?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&bytes).ok_or("Unable to create PipeWire video format")?];
    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|error| format!("Unable to connect to the screen-share video stream: {error}"))?;

    let stop_loop = main_loop.clone();
    let _stop_listener = stop_receiver.attach(main_loop.loop_(), move |_| stop_loop.quit());
    main_loop.run();
    Ok(())
}

fn set_capture_error(shared: &Arc<Mutex<SharedFrame>>, error: String) {
    if let Ok(mut shared) = shared.lock() {
        shared.error = Some(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_token_is_kept_in_local_state() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wayland-restore-token.json");
        assert_eq!(read_restore_token(&path).unwrap(), None);

        crate::settings::save_json(
            &StoredRestoreToken {
                token: "portal-token".into(),
            },
            &path,
        )
        .unwrap();
        assert_eq!(
            read_restore_token(&path).unwrap(),
            Some("portal-token".into())
        );
    }

    #[test]
    fn invalid_restore_token_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wayland-restore-token.json");
        std::fs::write(&path, b"not-json").unwrap();

        assert!(read_restore_token(&path).is_err());
    }

    #[test]
    fn region_sampling_respects_pipewire_stride_and_bgra_order() {
        let (width, height, stride) = (4usize, 4usize, 20usize);
        let mut pixels = vec![0; stride * height];
        for y in 0..height {
            for x in 0..width {
                let offset = y * stride + x * 4;
                let color = if x >= 2 && y >= 2 {
                    [0, 0, 255, 255]
                } else {
                    [255, 0, 0, 255]
                };
                pixels[offset..offset + 4].copy_from_slice(&color);
            }
        }
        let frame = Frame {
            width: width as u32,
            height: height as u32,
            stride,
            bgra: true,
            pixels,
            updated: Instant::now(),
        };
        let source = crate::capture_source::Source::Region {
            left: 500,
            top: 500,
            width: 500,
            height: 500,
        };
        let settings = Settings {
            count: 16,
            exclude_bars: false,
            ..Settings::default()
        };
        let (colors, dimensions) =
            sample_frame(&frame, &settings, &source, &mut lighting::Crop::default()).unwrap();

        assert_eq!(dimensions, (width as u32, height as u32));
        assert_eq!(colors.len(), settings.count);
        assert!(colors.iter().all(|color| color[0] > color[2]));
    }
}
