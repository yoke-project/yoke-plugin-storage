//! Bridges the window and the storage Plugin, through the interface contract alone.
//!
//! - **Reading.** `storage.devices`, `storage.usage` and `storage.io` are streams whose records carry a
//!   sequence: for each, the panel subscribes first, starts it where it does not flow, then asks the
//!   question of the same name, and drops every frame at or below the sequence it was answered with. The
//!   three records together make the list: the devices, how full each mounted one is, and its I/O.
//! - **Acting.** Mount, unmount, unlock, lock, eject and power off are commands sent as they are; a
//!   passphrase goes in the command and the field is emptied. A format or a partition is planned first
//!   with `storage.plan`: the plan is shown, and the command goes only once the device's node is typed,
//!   carrying the plan's digest. Every acknowledgement is the message at the top.
//! - **The events** are the Core's events about the unit: its state, its health, the occurrences it
//!   reports — a drive attached or removed, a filesystem mounted, low on space, a drive failing.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use tokio::runtime::Handle;
use tokio::time::{interval, sleep};
use yoke_proto::interface::v1::subscribed::Carries;
use yoke_sdk::interface::{Attachment, Filter, Options};

use crate::{DeviceRow, MainWindow};

const DEVICES: &str = "storage.devices";
const USAGE: &str = "storage.usage";
const IO: &str = "storage.io";
const PLAN: &str = "storage.plan";
const MAX_EVENTS: usize = 300;
const EVENTS_REDRAW: Duration = Duration::from_millis(500);
const AGAIN: Duration = Duration::from_secs(2);

/// Work for the attachment, given the context once there is one.
type Job = Box<dyn FnOnce(Ctx) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

#[derive(Default)]
struct Log {
    lines: VecDeque<String>,
    dirty: bool,
}

/// The three records as last received.
#[derive(Default)]
struct Picture {
    devices: Value,
    usage: Value,
    io: Value,
}

pub struct Shared {
    unit: String,
    attachment: OnceLock<Arc<Attachment>>,
    started: Mutex<Vec<String>>,
}

#[derive(Clone)]
struct Ctx {
    at: Arc<Attachment>,
    unit: String,
    ui: Weak<MainWindow>,
    log: Arc<Mutex<Log>>,
    picture: Arc<Mutex<Picture>>,
    /// The command a plan was made for, with its digest and its confirmation in it.
    planned: Arc<Mutex<Option<(String, Value)>>>,
    t0: Instant,
    shared: Arc<Shared>,
}

fn say(ui: &Weak<MainWindow>, msg: impl Into<String>) {
    let m = msg.into();
    let _ = ui.upgrade_in_event_loop(move |u| u.set_message(m.into()));
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn size(b: u64) -> String {
    let mut v = b as f64;
    for unit in ["B", "kB", "MB", "GB", "TB"] {
        if v < 1000.0 || unit == "TB" {
            return if unit == "B" { format!("{b} B") } else { format!("{v:.1} {unit}") };
        }
        v /= 1000.0;
    }
    unreachable!()
}

/// What a command line says to a person: the Core's prefix taken away.
fn plain(e: &str) -> String {
    e.strip_prefix("unit.failed: ").unwrap_or(e).to_string()
}

pub fn start(rt: Handle, address: String, unit: String, ui: &MainWindow) -> Arc<Shared> {
    let shared = Arc::new(Shared { unit: unit.clone(), attachment: OnceLock::new(), started: Mutex::new(Vec::new()) });
    let weak = ui.as_weak();
    let log = Arc::new(Mutex::new(Log::default()));
    let picture = Arc::new(Mutex::new(Picture::default()));
    let planned: Arc<Mutex<Option<(String, Value)>>> = Arc::new(Mutex::new(None));
    let ready: Arc<OnceLock<Ctx>> = Arc::new(OnceLock::new());

    // Runs `job` with the context once attached.
    let on = {
        let (ready, rt, weak) = (ready.clone(), rt.clone(), weak.clone());
        move |job: Job| match ready.get() {
            Some(c) => {
                rt.spawn(job(c.clone()));
            }
            None => say(&weak, "Not attached to the application yet"),
        }
    };

    {
        let (picture, weak, planned) = (picture.clone(), weak.clone(), planned.clone());
        ui.on_select(move |path| {
            let title = title_of(&picture.lock().unwrap().devices, &path);
            *planned.lock().unwrap() = None;
            let _ = weak.upgrade_in_event_loop(move |u| {
                u.set_selected(path);
                u.set_selected_title(title.into());
                u.set_plan_text("".into());
                u.set_confirm_typed("".into());
            });
        });
    }
    {
        let on = on.clone();
        ui.on_act(move |verb, device| {
            let (verb, device) = (verb.to_string(), device.to_string());
            on(Box::new(move |c| {
                Box::pin(async move {
                    let r#type = format!("storage.{}", verb.replace('_', "-"));
                    report(&c, command(&c, &r#type, json!({ "device": device })).await);
                })
            }));
        });
    }
    {
        let on = on.clone();
        ui.on_unlock(move |device, passphrase| {
            let (device, passphrase) = (device.to_string(), passphrase.to_string());
            on(Box::new(move |c| {
                Box::pin(async move {
                    let payload = json!({ "device": device, "passphrase": passphrase });
                    report(&c, command(&c, "storage.unlock", payload).await);
                })
            }));
        });
    }
    {
        let (on, weak) = (on.clone(), weak.clone());
        ui.on_plan(move |action, device| {
            let (action, device) = (action.to_string(), device.to_string());
            // On the event loop: the fields a format takes are read as they are typed.
            let (fstype, label) = match weak.upgrade() {
                Some(u) if action == "format" => (u.get_fstype().to_string(), u.get_label().to_string()),
                _ => (String::new(), String::new()),
            };
            on(Box::new(move |c| Box::pin(plan(c, action, device, fstype, label))));
        });
    }
    {
        let on = on.clone();
        ui.on_carry_out(move || {
            on(Box::new(move |c| {
                Box::pin(async move {
                    let Some((r#type, payload)) = c.planned.lock().unwrap().take() else { return };
                    report(&c, command(&c, &r#type, payload).await);
                    let _ = c.ui.upgrade_in_event_loop(|u| {
                        u.set_plan_text("".into());
                        u.set_confirm_typed("".into());
                    });
                })
            }));
        });
    }
    {
        let (log, weak) = (log.clone(), weak.clone());
        ui.on_clear_events(move || {
            let mut l = log.lock().unwrap();
            l.lines.clear();
            l.dirty = false;
            let _ = weak.upgrade_in_event_loop(|u| u.set_events(ModelRc::new(VecModel::default())));
        });
    }

    let shared2 = shared.clone();
    rt.spawn(async move {
        let at = match Attachment::attach(&address, Options::new()).await {
            Ok(at) => Arc::new(at),
            Err(e) => {
                say(&weak, format!("Cannot attach to {address}: {e}"));
                return;
            }
        };
        let _ = shared2.attachment.set(at.clone());
        let c = Ctx { at, unit, ui: weak, log, picture, planned, t0: Instant::now(), shared: shared2 };
        let _ = ready.set(c.clone());
        say(&c.ui, "Attached");
        tokio::spawn(redraw_events(c.clone()));
        tokio::spawn(events(c.clone()));
        for stream in [DEVICES, USAGE, IO] {
            tokio::spawn(follow(c.clone(), stream));
        }
    });
    shared
}

/// Once the window has closed: the streams this panel started are stopped.
pub async fn finish(shared: Arc<Shared>) {
    let Some(at) = shared.attachment.get() else { return };
    let started = std::mem::take(&mut *shared.started.lock().unwrap());
    for stream in started {
        let _ = tokio::time::timeout(Duration::from_secs(2), at.stop_stream(&shared.unit, &stream)).await;
    }
}

async fn command(c: &Ctx, r#type: &str, payload: Value) -> Result<String, String> {
    match c.at.command(&c.unit, r#type, payload.to_string().as_bytes()).await {
        Ok(ack) => match ack.outcome {
            2 => Ok(ack.line),
            1 => Ok(format!("still running — {}", ack.line)),
            _ => Err(ack.line),
        },
        Err(e) => Err(plain(&e.to_string())),
    }
}

fn report(c: &Ctx, done: Result<String, String>) {
    match done {
        Ok(line) => say(&c.ui, line),
        Err(e) => say(&c.ui, format!("Not done: {e}")),
    }
}

async fn ask(c: &Ctx, r#type: &str, payload: &Value) -> Result<Value, String> {
    let answer = c.at.ask(&c.unit, r#type, payload.to_string().as_bytes()).await.map_err(|e| plain(&e.to_string()))?;
    serde_json::from_slice(&answer).map_err(|e| e.to_string())
}

/// Asks the plan of a format or a partition, and shows it; the command waits for the confirmation.
async fn plan(c: Ctx, action: String, device: String, fstype: String, label: String) {
    let mut request = json!({ "device": device });
    if action == "format" {
        request["fstype"] = json!(fstype);
        if !label.is_empty() {
            request["label"] = json!(label);
        }
    }
    let mut asked = request.clone();
    asked["action"] = json!(action);
    match ask(&c, PLAN, &asked).await {
        Ok(p) => {
            let allowed = p["allowed"].as_bool().unwrap_or(false);
            let confirm = s(&p["confirm"]);
            request["plan"] = p["digest"].clone();
            request["confirm"] = json!(confirm);
            *c.planned.lock().unwrap() = allowed.then(|| (s(&p["command"]), request));
            let text = s(&p["text"]);
            let _ = c.ui.upgrade_in_event_loop(move |u| {
                u.set_plan_text(text.into());
                u.set_plan_allowed(allowed);
                u.set_plan_confirm(confirm.into());
                u.set_confirm_typed("".into());
            });
        }
        Err(e) => say(&c.ui, format!("No plan: {e}")),
    }
}

fn log(c: &Ctx, line: String) {
    let mut l = c.log.lock().unwrap();
    l.lines.push_front(format!("+{:>8.3}s  {line}", c.t0.elapsed().as_secs_f32()));
    l.lines.truncate(MAX_EVENTS);
    l.dirty = true;
}

/// One stream, the late subscriber's way: subscribe, start, ask, and drop what the answer already held.
async fn follow(c: Ctx, stream: &'static str) {
    loop {
        match c.at.subscribe_stream(&c.unit, stream).await {
            Ok(mut delivery) => {
                if !delivery.flowing {
                    match c.at.start_stream(&c.unit, stream).await {
                        Ok(_) => c.shared.started.lock().unwrap().push(stream.to_string()),
                        Err(e) => log(&c, format!("{stream} cannot be started: {e}")),
                    }
                }
                let mut seen = 0u64;
                match ask(&c, stream, &json!({})).await {
                    Ok(v) => {
                        seen = v["sequence"].as_u64().unwrap_or(0);
                        on_record(&c, stream, v);
                    }
                    Err(e) => say(&c.ui, format!("{stream} cannot be asked: {e}")),
                }
                loop {
                    match delivery.next().await {
                        Ok(Some(frame)) => {
                            let Ok(v) = serde_json::from_slice::<Value>(&frame.payload) else { continue };
                            let sequence = v["sequence"].as_u64().unwrap_or(0);
                            if sequence > seen {
                                seen = sequence;
                                on_record(&c, stream, v);
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            log(&c, format!("{stream}: {e}"));
                            break;
                        }
                    }
                }
                log(&c, format!("{stream}: the delivery ended; subscribing again"));
            }
            Err(e) => log(&c, format!("{stream} cannot be subscribed to: {e}")),
        }
        sleep(AGAIN).await;
    }
}

fn on_record(c: &Ctx, stream: &str, v: Value) {
    if stream == DEVICES {
        log(c, format!("devices  #{} {} drive(s)", v["sequence"], v["drives"].as_array().map_or(0, Vec::len)));
    }
    let rows = {
        let mut p = c.picture.lock().unwrap();
        match stream {
            DEVICES => p.devices = v,
            USAGE => p.usage = v,
            _ => p.io = v,
        }
        rows(&p)
    };
    let _ = c.ui.upgrade_in_event_loop(move |u| {
        u.set_devices(ModelRc::new(VecModel::from(rows)));
        if u.get_message() == "Attached" || u.get_message() == "Starting..." {
            u.set_message("Ready".into());
        }
    });
}

fn title_of(devices: &Value, path: &str) -> String {
    let d = devices["devices"].as_array().into_iter().flatten().find(|d| d["path"] == path);
    match d {
        Some(d) => format!("{} · {}", path, detail(devices, d)),
        None => path.to_string(),
    }
}

fn detail(picture: &Value, d: &Value) -> String {
    let mut parts = vec![size(d["size"].as_u64().unwrap_or(0)), s(&d["kind"])];
    if let Some(f) = d["fstype"].as_str() {
        parts.push(f.to_string());
    }
    if d["usage"] == "crypto" {
        parts.push(match d["cleartext"].as_str() {
            Some(c) => format!("unlocked as {c}"),
            None => "locked".to_string(),
        });
    }
    if d["removable"] == true {
        parts.push("removable".into());
    }
    let drive = d["drive"].as_str().and_then(|id| picture["drives"].as_array()?.iter().find(|x| x["id"] == id));
    if drive.is_some_and(|x| x["failing"] == true) {
        parts.push("THE DRIVE SAYS IT IS FAILING".into());
    }
    parts.join(" · ")
}

/// The devices as a tree: each disk, then what sits on it, deeper each time.
fn rows(p: &Picture) -> Vec<DeviceRow> {
    let devices: Vec<&Value> = p.devices["devices"].as_array().into_iter().flatten().collect();
    let drives: HashMap<String, &Value> =
        p.devices["drives"].as_array().into_iter().flatten().map(|d| (s(&d["id"]), d)).collect();
    let used: HashMap<String, (i32, String)> = p.usage["filesystems"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            let total = f["total"].as_u64().unwrap_or(0);
            let pct = if total == 0 { 0 } else { (f["used"].as_u64().unwrap_or(0) * 100 / total) as i32 };
            (s(&f["mountpoint"]), (pct, format!("{} free", size(f["free"].as_u64().unwrap_or(0)))))
        })
        .collect();
    let io: HashMap<String, String> = p.io["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let rate = |k: &str| size(r[k].as_f64().unwrap_or(0.0) as u64);
            (s(&r["device"]), format!("R {}/s  W {}/s", rate("read_bps"), rate("write_bps")))
        })
        .collect();
    let at = Lookups { all: &devices, drives: &drives, used: &used, io: &io, picture: &p.devices };
    let mut out = vec![];
    for root in devices.iter().filter(|d| d["parent"].is_null()) {
        walk(root, 0, &at, &mut out);
    }
    out
}

/// What a row is made from, besides its device.
struct Lookups<'a> {
    all: &'a [&'a Value],
    drives: &'a HashMap<String, &'a Value>,
    used: &'a HashMap<String, (i32, String)>,
    io: &'a HashMap<String, String>,
    picture: &'a Value,
}

fn walk(d: &Value, depth: i32, at: &Lookups, out: &mut Vec<DeviceRow>) {
    let path = s(&d["path"]);
    let drive = (depth == 0).then(|| at.drives.get(&s(&d["drive"]))).flatten();
    let title = match drive {
        Some(x) => {
            let name = format!("{} {}", s(&x["vendor"]), s(&x["model"])).trim().to_string();
            if name.is_empty() { path.clone() } else { format!("{name} — {path}") }
        }
        None => match d["label"].as_str() {
            Some(l) => format!("{path}  \"{l}\""),
            None => path.clone(),
        },
    };
    let mountpoint = d["mountpoints"].as_array().and_then(|m| m.first()).map(s).unwrap_or_default();
    let (pct, free) = at.used.get(&mountpoint).cloned().unwrap_or((0, String::new()));
    let mounted = match (mountpoint.is_empty(), free.is_empty()) {
        (true, _) => String::new(),
        (false, true) => mountpoint.clone(),
        (false, false) => format!("{mountpoint} · {free}"),
    };
    out.push(DeviceRow {
        path: path.clone().into(),
        depth,
        title: title.into(),
        detail: detail(at.picture, d).into(),
        mounted: mounted.into(),
        used_percent: pct,
        io: at.io.get(&path).cloned().unwrap_or_default().into(),
        drive: drive.is_some(),
    });
    for child in at.all.iter().filter(|c| c["parent"] == path.as_str()) {
        walk(child, depth + 1, at, out);
    }
}

async fn events(c: Ctx) {
    let filter = Filter { subject_kind: "unit".into(), subject_identity: c.unit.clone(), ..Default::default() };
    let mut sub = match c.at.subscribe(filter).await {
        Ok(s) => s,
        Err(e) => {
            log(&c, format!("events cannot be subscribed to: {e}"));
            return;
        }
    };
    loop {
        match sub.next().await {
            Ok(Some(sub)) => match sub.carries {
                Some(Carries::Event(e)) => {
                    let detail: Value = serde_json::from_slice(&e.detail).unwrap_or(Value::Null);
                    let line = detail["line"].as_str().map(str::to_string).unwrap_or_else(|| {
                        let d = detail.to_string();
                        if d.len() > 160 { format!("{}…", d.chars().take(160).collect::<String>()) } else { d }
                    });
                    let class = if e.occurrence.is_empty() { String::new() } else { format!(" {}", e.occurrence) };
                    log(&c, format!("event    {} {}{class} [{}] {line}", e.seq, e.r#type, e.severity));
                    // What the person should see at once: a drive failing, a filesystem filling, a job ending.
                    if e.occurrence.starts_with("storage.") && e.severity >= 30 {
                        say(&c.ui, line);
                    }
                }
                Some(Carries::Overflow(_)) => log(&c, "events: the panel fell behind and some were dropped".into()),
                _ => {}
            },
            Ok(None) => break,
            Err(e) => {
                log(&c, format!("events: {e}"));
                break;
            }
        }
    }
}

async fn redraw_events(c: Ctx) {
    let mut tick = interval(EVENTS_REDRAW);
    loop {
        tick.tick().await;
        let rows = {
            let mut l = c.log.lock().unwrap();
            if !l.dirty {
                continue;
            }
            l.dirty = false;
            l.lines.iter().map(|s| SharedString::from(s.as_str())).collect::<Vec<_>>()
        };
        let _ = c.ui.upgrade_in_event_loop(move |u| u.set_events(ModelRc::new(VecModel::from(rows))));
    }
}
