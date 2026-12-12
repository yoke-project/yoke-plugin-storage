//! The storage Plugin: the drives, the block devices, the mounts, the free space and the I/O, as
//! questions, commands, streams and occurrences.
//!
//! - **`storage.devices` is a question and a stream of the same record**, with a sequence: every drive and
//!   every block device, whole, read again whenever UDisks2, or the kernel where there is no UDisks2, says
//!   one changed. The record names the `backend` it was read from. A client that subscribes
//!   and then asks holds the present, and drops what the stream brings at or below the sequence it was
//!   answered with. A change is counted once, whether or not the stream flows.
//! - **`storage.usage` and `storage.io` are readings**: the free space of every filesystem mounted from a
//!   block device, and the I/O of every device, read at the interval the application sets and only while
//!   the stream flows. Each reading is counted, and a question answers the last one with its sequence; asked
//!   while its stream does not flow, it reads at once.
//! - **The disks keep a recent history of their I/O where the application asks for one**
//!   (`--history-seconds`): read on a clock of its own, every `--history-step-ms`, whether or not
//!   `storage.io` flows, counted in its sequence, and answered by `storage.history`. A disk whole, never a
//!   partition; a disk that goes takes its history with it.
//! - **Reading is never limited; a change is a command.** Every command is planned first by the guard,
//!   from a fresh reading: the system's own devices are never changed, and the application's `--allow` and
//!   `--protect` say which others may be. Formatting and partitioning destroy what is there, so they are
//!   carried out only as planned — the command carries the digest `storage.plan` answered — and confirmed
//!   with the device's node. polkit still decides what the account may do.
//! - **A passphrase is handed to UDisks2 and written nowhere**: no log line, acknowledgement or failure's
//!   message carries it, and a payload that does not parse is described by where it fails, not by what it
//!   holds.
//! - **Every occurrence carries its facts as JSON in its detail**, which is what an interface client
//!   receives; the line is for the log.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use yoke_sdk::plugin::{Capability, Command, Declaration, Event, Object, Outcome, Question, Severity, Stream, Unit};

use crate::backend::{
    DiskStat, Drive, FormatRequest, MountEntry, PartitionRequest, Secret, Snapshot, StorageBackend, StorageError,
};
use crate::guard::{self, Action, Policy, Verb};
use crate::history::{History, Refusal, Series, MAX_POINTS};

pub const PLUGIN: &str = "com.yoke.storage";
/// The format every answer, sample and detail states as `schema`.
pub const SCHEMA: u32 = 1;

/// Every drive and every block device, with the sequence of the change it reflects.
pub const DEVICES: &str = "storage.devices";
/// The kernel's mount table.
pub const MOUNTS: &str = "storage.mounts";
/// The free space of every filesystem mounted from a block device.
pub const USAGE: &str = "storage.usage";
/// The reads, the writes and the busy time of every device.
pub const IO: &str = "storage.io";
/// A drive's self-assessment and temperature.
pub const HEALTH: &str = "storage.health";
/// What polkit lets this account do with UDisks2.
pub const PERMISSIONS: &str = "storage.permissions";
/// What a command would do, and why it would be refused, without doing it.
pub const PLAN: &str = "storage.plan";
/// The disks' recent I/O, where the application keeps it.
pub const HISTORY: &str = "storage.history";
pub const QUERIES: [&str; 8] = [DEVICES, MOUNTS, USAGE, IO, HEALTH, PERMISSIONS, PLAN, HISTORY];

pub const MOUNT: &str = "storage.mount";
pub const UNMOUNT: &str = "storage.unmount";
pub const UNLOCK: &str = "storage.unlock";
pub const LOCK: &str = "storage.lock";
pub const EJECT: &str = "storage.eject";
pub const POWER_OFF: &str = "storage.power-off";
pub const FORMAT: &str = "storage.format";
pub const PARTITION_CREATE: &str = "storage.partition.create";
pub const COMMANDS: [&str; 8] = [MOUNT, UNMOUNT, UNLOCK, LOCK, EJECT, POWER_OFF, FORMAT, PARTITION_CREATE];

pub const STREAMS: [&str; 3] = [DEVICES, USAGE, IO];

/// A drive came: a stick plugged in, a card inserted.
pub const DRIVE_ADDED: &str = "storage.drive.added";
/// A drive went; at 30 when something on it was still mounted.
pub const DRIVE_REMOVED: &str = "storage.drive.removed";
pub const MOUNTED: &str = "storage.mounted";
pub const UNMOUNTED: &str = "storage.unmounted";
/// A drive's own self-assessment says it is failing.
pub const DRIVE_FAILING: &str = "storage.drive.failing";
/// A filesystem's free space fell below the application's threshold.
pub const SPACE_LOW: &str = "storage.space.low";
/// A command acknowledged as still running finished.
pub const JOB_FINISHED: &str = "storage.job.finished";
pub const OCCURRENCES: [&str; 7] = [DRIVE_ADDED, DRIVE_REMOVED, MOUNTED, UNMOUNTED, DRIVE_FAILING, SPACE_LOW, JOB_FINISHED];

/// How long a command waits for UDisks2 before it is acknowledged as accepted and still running.
pub const COMMAND_WAIT: Duration = Duration::from_secs(25);

/// One capability per question, command, stream and occurrence: an operator may grant reading and
/// withhold acting, and grant a mount without granting a format.
pub fn declaration() -> Declaration {
    let answer = |q: &&str| Capability { name: format!("query.{q}.answer"), governs: Object::Query(q.to_string()) };
    let accept = |c: &&str| Capability { name: format!("command.{c}.accept"), governs: Object::Command(c.to_string()) };
    let publish = |s: &&str| Capability { name: format!("stream.{s}.publish"), governs: Object::Stream(s.to_string()) };
    let report = |o: &&str| Capability { name: format!("event.{o}.report"), governs: Object::Occurrence(o.to_string()) };
    // Each is the whole picture again, with its sequence, so a lost one is made good by the next.
    let whole = |id: &str| Stream { id: id.into(), tolerates_loss: true, tolerates_reorder: false, max_frame: 0 };
    Declaration {
        id: PLUGIN.into(),
        queries: QUERIES.iter().map(|q| q.to_string()).collect(),
        commands: COMMANDS.iter().map(|c| c.to_string()).collect(),
        streams: STREAMS.iter().map(|s| whole(s)).collect(),
        occurrences: OCCURRENCES.iter().map(|o| o.to_string()).collect(),
        capabilities: QUERIES
            .iter()
            .map(answer)
            .chain(COMMANDS.iter().map(accept))
            .chain(STREAMS.iter().map(publish))
            .chain(OCCURRENCES.iter().map(report))
            .collect(),
        ..Default::default()
    }
}

/// What the application sets among the unit's arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub policy: Policy,
    /// How often `storage.io` reads, while it flows: `--io-interval-ms`, 2000 by default.
    pub io_interval: Duration,
    /// How often `storage.usage` reads, while it flows: `--usage-interval-ms`, 10000 by default.
    pub usage_interval: Duration,
    /// Below this share of free space a filesystem is reported low: `--space-low-percent`, 10 by
    /// default, 0 for never.
    pub space_low_percent: u8,
    /// How far back the disks' I/O history goes: `--history-seconds`, 0 by default, none.
    pub history_seconds: u64,
    /// How often the history reads, whether or not `storage.io` flows: `--history-step-ms`, 10000 by
    /// default.
    pub history_step: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            policy: Policy::default(),
            io_interval: Duration::from_millis(2000),
            usage_interval: Duration::from_millis(10_000),
            space_low_percent: 10,
            history_seconds: 0,
            history_step: Duration::from_millis(10_000),
        }
    }
}

impl Config {
    /// The configuration, and what in the arguments could not be read and was left at its default.
    pub fn from_args(args: &[String]) -> (Config, Vec<String>) {
        let mut c = Config { policy: Policy::from_args(args), ..Default::default() };
        let mut unread = vec![];
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut number = |least: u64, most: u64| match it.next().and_then(|v| v.parse::<u64>().ok()) {
                Some(n) if (least..=most).contains(&n) => Some(n),
                _ => {
                    unread.push(format!("{a} takes a number from {least} to {most}"));
                    None
                }
            };
            match a.as_str() {
                "--io-interval-ms" => c.io_interval = number(200, 3_600_000).map_or(c.io_interval, Duration::from_millis),
                "--usage-interval-ms" => {
                    c.usage_interval = number(1000, 3_600_000).map_or(c.usage_interval, Duration::from_millis)
                }
                "--space-low-percent" => c.space_low_percent = number(0, 99).map_or(c.space_low_percent, |n| n as u8),
                "--history-seconds" => c.history_seconds = number(0, 7 * 86_400).unwrap_or(c.history_seconds),
                "--history-step-ms" => {
                    c.history_step = number(1000, 3_600_000).map_or(c.history_step, Duration::from_millis)
                }
                "--allow" | "--protect" | "--backend" => {
                    it.next();
                }
                other => unread.push(format!("{other} is not an argument of the Plugin")),
            }
        }
        (c, unread)
    }
}

/// What went wrong, in the Plugin's own terms.
#[derive(Debug)]
pub enum Error {
    /// The payload is not what the question or the command takes.
    Invalid(String),
    /// The guard said no: the reasons, one after the other.
    Refused(String),
    /// What was asked for is not kept.
    NotFound(String),
    /// What this deployment will never give, as the application set it up.
    Unsupported(String),
    Storage(StorageError),
}

impl From<StorageError> for Error {
    fn from(e: StorageError) -> Self {
        Error::Storage(e)
    }
}

/// The code a failure is reported under.
pub fn code(e: &Error) -> &'static str {
    match e {
        Error::Invalid(_) => "invalid",
        Error::Refused(_) => "refused",
        Error::NotFound(_) => "not_found",
        Error::Unsupported(_) => "unsupported",
        Error::Storage(e) => match e {
            StorageError::Unavailable(_) => "unavailable",
            StorageError::NotFound(_) => "not_found",
            StorageError::PermissionDenied(_) => "permission_denied",
            StorageError::Unsupported(_) => "unsupported",
            StorageError::Busy(_) => "busy",
            StorageError::Invalid(_) => "invalid",
            StorageError::Bus(_) => "backend",
        },
    }
}

/// The message beside the code. UDisks2's own words are passed on; none of them is a secret, since
/// UDisks2 is handed a passphrase and never says it back.
pub fn message(e: &Error) -> String {
    match e {
        Error::Invalid(m) | Error::Refused(m) | Error::NotFound(m) | Error::Unsupported(m) => m.clone(),
        Error::Storage(e) => e.to_string(),
    }
}

/// Reads a payload, an empty one as `{}`. A payload that does not parse is described by the kind of the
/// fault and where it is, never by the text that failed: the text may be a passphrase.
fn input<T: DeserializeOwned>(what: &str, payload: &[u8]) -> Result<T, Error> {
    let payload = if payload.iter().all(u8::is_ascii_whitespace) { b"{}".as_slice() } else { payload };
    serde_json::from_slice(payload).map_err(|e| {
        let kind = match e.classify() {
            serde_json::error::Category::Data => "a field is missing, unknown or of the wrong type",
            serde_json::error::Category::Syntax | serde_json::error::Category::Eof => "it is not JSON",
            serde_json::error::Category::Io => "it cannot be read",
        };
        Error::Invalid(format!("the payload is not what {what} takes: {kind}, at line {} column {}", e.line(), e.column()))
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NoInput {}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MountsInput {
    /// The pseudo filesystems too: proc, tmpfs, cgroup, overlays.
    pub all: bool,
}

/// What `storage.history` takes.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryInput {
    /// `storage.io`, the one stream with a history; it is the one when absent.
    pub stream: Option<String>,
    /// The series wanted, by name; all when absent.
    pub series: Option<Vec<String>>,
    /// The span back from now; all that is kept when absent.
    pub seconds: Option<u64>,
    /// At most how many points a series.
    pub points: Option<usize>,
}

/// The series a disk's history keeps, named after it, in the order [`Storage::read_history`] gives them.
pub fn disk_series(disk: &str) -> Vec<Series> {
    vec![
        Series::new(format!("{disk}.read_bps"), Some("B/s")),
        Series::new(format!("{disk}.write_bps"), Some("B/s")),
        Series::new(format!("{disk}.busy_percent"), Some("%")),
    ]
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HealthInput {
    pub drive: Option<String>,
}

/// The payload of `storage.plan`, which names the action, and of a command, which is the action. The
/// fields an action does not take are refused, so that nothing given is quietly ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Request {
    pub action: Option<Verb>,
    pub device: String,
    /// A mount's.
    pub options: Option<String>,
    /// A format's.
    pub fstype: Option<String>,
    pub label: Option<String>,
    /// A partition's.
    pub offset: Option<u64>,
    pub size: Option<u64>,
    pub r#type: Option<String>,
    pub name: Option<String>,
    /// An unlock's, and only a command's.
    pub passphrase: Option<Secret>,
    /// A destructive command's: the digest `storage.plan` answered, and the device's node.
    pub plan: Option<String>,
    pub confirm: Option<String>,
}

impl Request {
    fn action(&self, verb: Verb) -> Result<Action, Error> {
        if self.device.is_empty() {
            return Err(Error::Invalid("the payload names no device: {\"device\": \"/dev/…\"}".into()));
        }
        let only = |given: bool, field: &str, who: &str| {
            if given {
                Err(Error::Invalid(format!("{field} belongs to {who} only")))
            } else {
                Ok(())
            }
        };
        only(self.options.is_some() && verb != Verb::Mount, "options", "a mount")?;
        only((self.fstype.is_some() || self.label.is_some()) && verb != Verb::Format, "fstype and label", "a format")?;
        only(
            (self.offset.is_some() || self.size.is_some() || self.r#type.is_some() || self.name.is_some())
                && verb != Verb::CreatePartition,
            "offset, size, type and name",
            "a partition",
        )?;
        only(self.passphrase.is_some() && verb != Verb::Unlock, "passphrase", "an unlock")?;
        let device = self.device.clone();
        Ok(match verb {
            Verb::Mount => Action::Mount { device, options: self.options.clone().filter(|o| !o.is_empty()) },
            Verb::Unmount => Action::Unmount { device },
            Verb::Unlock => Action::Unlock { device },
            Verb::Lock => Action::Lock { device },
            Verb::Eject => Action::Eject { device },
            Verb::PowerOff => Action::PowerOff { device },
            Verb::Format => Action::Format(FormatRequest {
                device,
                fstype: self.fstype.clone().filter(|f| !f.is_empty()).ok_or_else(|| Error::Invalid("a format needs fstype".into()))?,
                label: self.label.clone().filter(|l| !l.is_empty()),
            }),
            Verb::CreatePartition => Action::CreatePartition(PartitionRequest {
                device,
                offset: self.offset.unwrap_or(0),
                size: self.size.unwrap_or(0),
                r#type: self.r#type.clone().unwrap_or_default(),
                name: self.name.clone().unwrap_or_default(),
            }),
        })
    }
}

fn verb_of(command: &str) -> Option<Verb> {
    Some(match command {
        MOUNT => Verb::Mount,
        UNMOUNT => Verb::Unmount,
        UNLOCK => Verb::Unlock,
        LOCK => Verb::Lock,
        EJECT => Verb::Eject,
        POWER_OFF => Verb::PowerOff,
        FORMAT => Verb::Format,
        PARTITION_CREATE => Verb::CreatePartition,
        _ => return None,
    })
}

pub fn command_of(verb: Verb) -> &'static str {
    match verb {
        Verb::Mount => MOUNT,
        Verb::Unmount => UNMOUNT,
        Verb::Unlock => UNLOCK,
        Verb::Lock => LOCK,
        Verb::Eject => EJECT,
        Verb::PowerOff => POWER_OFF,
        Verb::Format => FORMAT,
        Verb::CreatePartition => PARTITION_CREATE,
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn drive_name(d: &Drive) -> String {
    let name = [d.vendor.as_str(), d.model.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        d.id.clone()
    } else {
        name
    }
}

/// An occurrence a change of the picture makes.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub occurrence: &'static str,
    pub severity: u8,
    pub line: String,
    pub detail: Value,
}

fn said(occurrence: &'static str, severity: u8, line: String, mut detail: Value) -> Said {
    detail["schema"] = json!(SCHEMA);
    detail["line"] = json!(line);
    Said { occurrence, severity, line, detail }
}

/// What changed between two pictures, as occurrences. Of the first picture only a failing drive is said:
/// the Plugin did not see the others come.
pub fn changes(before: Option<&Snapshot>, now: &Snapshot) -> Vec<Said> {
    let mut out = vec![];
    let Some(before) = before else {
        for d in now.drives.iter().filter(|d| d.failing == Some(true)) {
            out.push(failing(d));
        }
        return out;
    };
    for d in &now.drives {
        match before.drive(&d.id) {
            None => out.push(said(
                DRIVE_ADDED,
                10,
                format!("attached: {}, {}", drive_name(d), guard::size(d.size)),
                json!({ "drive": d.id, "vendor": d.vendor, "model": d.model, "size": d.size, "removable": d.removable, "device": d.device }),
            )),
            Some(b) if d.failing == Some(true) && b.failing != Some(true) => out.push(failing(d)),
            Some(_) => {}
        }
    }
    for d in before.drives.iter().filter(|d| now.drive(&d.id).is_none()) {
        let mounted: Vec<&String> = before
            .devices
            .iter()
            .filter(|b| b.drive.as_deref() == Some(d.id.as_str()) || before.drive_of(before.root_disk(b)).is_some_and(|r| r.id == d.id))
            .flat_map(|b| &b.mountpoints)
            .collect();
        let (severity, line) = if mounted.is_empty() {
            (10, format!("removed: {}", drive_name(d)))
        } else {
            (30, format!("removed while mounted: {} ({})", drive_name(d), mounted.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")))
        };
        out.push(said(DRIVE_REMOVED, severity, line, json!({ "drive": d.id, "vendor": d.vendor, "model": d.model, "mounted": mounted })));
    }
    for d in &now.devices {
        let was = before.device(&d.path).map(|b| b.mountpoints.as_slice()).unwrap_or(&[]);
        for mp in d.mountpoints.iter().filter(|m| !was.contains(m)) {
            out.push(said(
                MOUNTED,
                10,
                format!("{} mounted at {mp}", d.path),
                json!({ "device": d.path, "mountpoint": mp, "fstype": d.fstype, "label": d.label }),
            ));
        }
    }
    for b in &before.devices {
        let is = now.device(&b.path).map(|d| d.mountpoints.as_slice()).unwrap_or(&[]);
        for mp in b.mountpoints.iter().filter(|m| !is.contains(m)) {
            out.push(said(UNMOUNTED, 10, format!("{} unmounted from {mp}", b.path), json!({ "device": b.path, "mountpoint": mp })));
        }
    }
    out
}

fn failing(d: &Drive) -> Said {
    said(
        DRIVE_FAILING,
        70,
        format!("the drive {} says it is failing: copy what it holds elsewhere", drive_name(d)),
        json!({ "drive": d.id, "vendor": d.vendor, "model": d.model, "serial": d.serial, "device": d.device }),
    )
}

/// What the Plugin does on the Session, behind a trait so that a test can stand in for the Core.
pub trait Acts {
    fn answer(&self, q: &Question, payload: Vec<u8>) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
    fn fail(&self, q: &Question, code: &str, message: &str) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
    fn ack(&self, c: &Command, outcome: Outcome, line: &str) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
    /// An occurrence, its facts as JSON in its detail.
    fn report(&self, occurrence: &str, severity: u8, line: &str, detail: Value) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
    fn emit(&self, stream: &str, payload: Vec<u8>) -> impl std::future::Future<Output = Result<(), yoke_sdk::base::Error>>;
}

impl Acts for Unit {
    async fn answer(&self, q: &Question, payload: Vec<u8>) -> Result<(), yoke_sdk::base::Error> {
        Unit::answer(self, q, payload).await
    }
    async fn fail(&self, q: &Question, code: &str, message: &str) -> Result<(), yoke_sdk::base::Error> {
        Unit::fail(self, &q.id, code, message).await
    }
    async fn ack(&self, c: &Command, outcome: Outcome, line: &str) -> Result<(), yoke_sdk::base::Error> {
        Unit::ack(self, c, outcome, line).await
    }
    async fn report(&self, occurrence: &str, severity: u8, line: &str, detail: Value) -> Result<(), yoke_sdk::base::Error> {
        Unit::report(self, occurrence, Some(Severity::of(severity)), line, detail.to_string().into_bytes()).await
    }
    async fn emit(&self, stream: &str, payload: Vec<u8>) -> Result<(), yoke_sdk::base::Error> {
        Unit::emit(self, stream, payload).await
    }
}

/// A record and what counts it.
struct Counted {
    sequence: u64,
    body: Value,
    at: u64,
}

impl Counted {
    fn new() -> Self {
        Counted { sequence: 0, body: Value::Null, at: now_ms() }
    }

    fn record(&self) -> Value {
        let mut v = json!({ "schema": SCHEMA, "sequence": self.sequence, "at": self.at });
        if let (Some(v), Some(body)) = (v.as_object_mut(), self.body.as_object()) {
            v.extend(body.clone());
        }
        v
    }

    fn count(&mut self, body: Value) -> Value {
        self.sequence += 1;
        self.body = body;
        self.at = now_ms();
        self.record()
    }
}

/// The I/O readings, and the counters the next one is measured from — the stream's, while it flows, and
/// the history's, each on its own clock, so that each rate is the mean over its own interval. Then each
/// disk's history, by its name.
struct Io {
    counted: Counted,
    previous: Option<(Instant, Vec<DiskStat>)>,
    history_previous: Option<(Instant, Vec<DiskStat>)>,
    histories: BTreeMap<String, History>,
}

pub type Backend = Result<Arc<dyn StorageBackend>, StorageError>;

/// The Plugin's state: UDisks2, the records and their sequences, and which streams flow.
pub struct Storage {
    pub backend: Backend,
    config: Config,
    devices: Mutex<Counted>,
    picture: Mutex<Option<Snapshot>>,
    usage: Mutex<Counted>,
    /// The filesystems said to be low on space, until they are not.
    low: Mutex<BTreeSet<String>>,
    io: Mutex<Io>,
    /// One reading of the devices at a time: two would count one change twice.
    refreshing: tokio::sync::Mutex<()>,
    devices_flow: AtomicBool,
    usage_flows: AtomicBool,
    io_flows: AtomicBool,
}

impl Storage {
    pub fn new(backend: Backend, config: Config) -> Arc<Storage> {
        Arc::new(Storage {
            backend,
            config,
            devices: Mutex::new(Counted::new()),
            picture: Mutex::new(None),
            usage: Mutex::new(Counted::new()),
            low: Mutex::new(BTreeSet::new()),
            io: Mutex::new(Io { counted: Counted::new(), previous: None, history_previous: None, histories: BTreeMap::new() }),
            refreshing: tokio::sync::Mutex::new(()),
            devices_flow: AtomicBool::new(false),
            usage_flows: AtomicBool::new(false),
            io_flows: AtomicBool::new(false),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn udisks(&self) -> Result<&dyn StorageBackend, Error> {
        match &self.backend {
            Ok(b) => Ok(b.as_ref()),
            Err(e) => Err(Error::Storage(StorageError::Unavailable(e.to_string()))),
        }
    }

    fn flag(&self, stream: &str) -> Option<&AtomicBool> {
        match stream {
            DEVICES => Some(&self.devices_flow),
            USAGE => Some(&self.usage_flows),
            IO => Some(&self.io_flows),
            _ => None,
        }
    }

    pub fn flows(&self, stream: &str) -> bool {
        self.flag(stream).is_some_and(|f| f.load(Ordering::Relaxed))
    }

    /// How the unit is: a grade and a line, from the last picture.
    pub fn health(&self) -> (u8, String) {
        let Ok(b) = &self.backend else {
            return (50, "neither UDisks2 nor the kernel's files: every question and command is failed as unavailable".into());
        };
        let picture = self.picture.lock().unwrap();
        let Some(p) = picture.as_ref() else { return (30, format!("{} has given no picture yet", b.name())) };
        let failing: Vec<String> = p.drives.iter().filter(|d| d.failing == Some(true)).map(drive_name).collect();
        let line = if b.read_only() {
            format!("kernel, read-only (no UDisks2): {} drive(s), {} block device(s)", p.drives.len(), p.devices.len())
        } else {
            format!("UDisks2: {} drive(s), {} block device(s)", p.drives.len(), p.devices.len())
        };
        if failing.is_empty() {
            (0, line)
        } else {
            (40, format!("{line}; failing: {}", failing.join(", ")))
        }
    }

    /// Reads the devices again and says what changed: the picture counted, emitted where it flows, and
    /// the occurrences its change makes. The first reading counts as sequence 1.
    pub async fn refresh(&self, u: &impl Acts) -> Result<(), yoke_sdk::base::Error> {
        let Ok(b) = &self.backend else { return Ok(()) };
        let _one = self.refreshing.lock().await;
        let Ok(now) = b.snapshot().await else { return Ok(()) };
        let body = json!({ "backend": b.name(), "drives": now.drives, "devices": now.devices });
        let record = {
            let mut devices = self.devices.lock().unwrap();
            (devices.body != body).then(|| devices.count(body))
        };
        let Some(record) = record else { return Ok(()) };
        let before = self.picture.lock().unwrap().replace(now.clone());
        let mut first = Ok(());
        if self.flows(DEVICES) {
            first = u.emit(DEVICES, record.to_string().into_bytes()).await;
        }
        for s in changes(before.as_ref(), &now) {
            first = first.and(u.report(s.occurrence, s.severity, &s.line, s.detail).await);
        }
        first
    }

    /// One reading of the free space: counted, emitted where it flows, and a filesystem that fell below
    /// the threshold reported once, until it rises above it again.
    pub async fn read_usage(&self, u: &impl Acts) -> Result<Value, Error> {
        let b = self.udisks()?;
        // One filesystem mounted at several places — btrfs subvolumes, bind mounts — is one filesystem.
        let mut by_device: Vec<(MountEntry, Vec<String>)> = vec![];
        for m in b.mounts()?.into_iter().filter(|m| !m.pseudo) {
            match by_device.iter_mut().find(|(first, _)| first.source == m.source) {
                Some((_, places)) => places.push(m.mountpoint),
                None => {
                    let place = m.mountpoint.clone();
                    by_device.push((m, vec![place]));
                }
            }
        }
        let mut filesystems = vec![];
        let mut low = vec![];
        for (m, places) in by_device {
            let Some(s) = b.space(&m.mountpoint) else { continue };
            let free_percent = if s.total == 0 { 0.0 } else { s.free as f64 * 100.0 / s.total as f64 };
            // A filesystem written once and mounted read-only is full by design.
            let watched = !m.read_only && s.total > 0 && self.config.space_low_percent > 0;
            if watched && free_percent < f64::from(self.config.space_low_percent) {
                low.push((m.clone(), s, free_percent));
            }
            filesystems.push(json!({
                "device": m.source, "mountpoint": m.mountpoint, "mountpoints": places, "fstype": m.fstype,
                "read_only": m.read_only, "total": s.total, "used": s.used, "free": s.free,
                "free_percent": (free_percent * 10.0).round() / 10.0,
            }));
        }
        let record = self.usage.lock().unwrap().count(json!({ "filesystems": filesystems }));
        if self.flows(USAGE) {
            let _ = u.emit(USAGE, record.to_string().into_bytes()).await;
        }
        let fresh: Vec<_> = {
            let mut said = self.low.lock().unwrap();
            let now: BTreeSet<String> = low.iter().map(|(m, _, _)| m.source.clone()).collect();
            said.retain(|d| now.contains(d));
            low.into_iter().filter(|(m, _, _)| said.insert(m.source.clone())).collect()
        };
        for (m, s, free_percent) in fresh {
            let line = format!(
                "{} is low on space: {:.0}% free, {} of {}",
                m.mountpoint,
                free_percent.floor(),
                guard::size(s.free),
                guard::size(s.total)
            );
            let detail = json!({
                "schema": SCHEMA, "line": line, "device": m.source, "mountpoint": m.mountpoint,
                "free": s.free, "total": s.total, "free_percent": (free_percent * 10.0).round() / 10.0,
                "threshold_percent": self.config.space_low_percent,
            });
            let _ = u.report(SPACE_LOW, 50, &line, detail).await;
        }
        Ok(record)
    }

    /// One reading of the I/O, measured from the one before: counted, and emitted where it flows. The
    /// first reading has nothing to be measured from, and says no rates.
    pub async fn read_io(&self, u: &impl Acts) -> Result<Value, Error> {
        let record = self.measure(false)?;
        if self.flows(IO) {
            let _ = u.emit(IO, record.to_string().into_bytes()).await;
        }
        Ok(record)
    }

    /// Whether the application keeps a history of the disks' I/O, which the caller reads it for on a
    /// clock of the history's step.
    pub fn keeps_history(&self) -> bool {
        self.config.history_seconds > 0
    }

    /// One reading for the history, on its own clock, where the application keeps one: counted in
    /// `storage.io`'s sequence, never emitted.
    pub fn read_history(&self) -> Result<(), Error> {
        if self.keeps_history() {
            self.measure(true)?;
        }
        Ok(())
    }

    /// Reads the counters and measures them from the last reading on the same clock, and counts the
    /// reading. The history's is also folded into each disk's history: a disk seen for the first time
    /// starts one, a disk gone takes its own away.
    fn measure(&self, for_history: bool) -> Result<Value, Error> {
        let b = self.udisks()?;
        let stats: Vec<DiskStat> = b
            .diskstats()?
            .into_iter()
            .filter(|s| !["loop", "ram", "zram"].iter().any(|p| s.name.starts_with(p)))
            .collect();
        let at = Instant::now();
        let mut guard = self.io.lock().unwrap();
        let io = &mut *guard;
        let previous = if for_history { &mut io.history_previous } else { &mut io.previous };
        // Per device that was there before: read and written bytes a second, I/Os a second, busy percent.
        let (interval_ms, measured) = match &*previous {
            Some((then, before)) => {
                let dt = at.duration_since(*then).as_secs_f64().max(0.001);
                let measured: Vec<(&DiskStat, [f64; 5])> = stats
                    .iter()
                    .filter_map(|s| {
                        let p = before.iter().find(|p| p.name == s.name)?;
                        let d = |a: u64, b: u64| a.saturating_sub(b) as f64;
                        Some((
                            s,
                            [
                                (d(s.sectors_read, p.sectors_read) * 512.0 / dt).round(),
                                (d(s.sectors_written, p.sectors_written) * 512.0 / dt).round(),
                                (d(s.reads, p.reads) / dt * 10.0).round() / 10.0,
                                (d(s.writes, p.writes) / dt * 10.0).round() / 10.0,
                                ((d(s.io_ms, p.io_ms) / (dt * 10.0)).clamp(0.0, 100.0) * 10.0).round() / 10.0,
                            ],
                        ))
                    })
                    .collect();
                (Some((dt * 1000.0).round() as u64), measured)
            }
            None => (None, vec![]),
        };
        let devices: Vec<Value> = measured
            .iter()
            .map(|(s, [r, w, ri, wi, busy])| {
                json!({
                    "device": format!("/dev/{}", s.name),
                    "read_bps": r, "write_bps": w, "read_iops": ri, "write_iops": wi,
                    "busy_percent": busy, "in_flight": s.in_flight,
                })
            })
            .collect();
        let record = io.counted.count(json!({ "interval_ms": interval_ms, "devices": devices }));
        if for_history {
            let (at_ms, sequence) = (io.counted.at, io.counted.sequence);
            let disks: Vec<&DiskStat> = stats.iter().filter(|s| s.disk).collect();
            io.histories.retain(|name, _| disks.iter().any(|d| &d.name == name));
            let span_ms = self.config.history_seconds.saturating_mul(1000);
            let step_ms = self.config.history_step.as_millis() as u64;
            for d in disks {
                let values = match measured.iter().find(|(s, _)| s.name == d.name) {
                    Some((_, [r, w, _, _, busy])) => [Some(*r), Some(*w), Some(*busy)],
                    None => [None; 3],
                };
                io.histories
                    .entry(d.name.clone())
                    .or_insert_with(|| History::new(disk_series(&d.name), step_ms, span_ms))
                    .record(at_ms, sequence, &values);
            }
        }
        let now = stats;
        if for_history {
            io.history_previous = Some((at, now));
        } else {
            io.previous = Some((at, now));
        }
        Ok(record)
    }

    /// The answer to `storage.history`: the disks' history at `now`, or why there is none to give. The
    /// series of every disk in one answer, which holds at most [`MAX_POINTS`] across them.
    pub fn history(&self, i: HistoryInput, now: u64) -> Result<Value, Error> {
        let stream = i.stream.as_deref().unwrap_or(IO);
        if stream != IO {
            return Err(Error::NotFound(format!("{stream} keeps no history: {IO} is the stream with one")));
        }
        if !self.keeps_history() {
            return Err(Error::Unsupported("the application keeps no history: --history-seconds is 0".into()));
        }
        self.udisks()?;
        if let Some(p) = i.points.filter(|p| !(2..=MAX_POINTS).contains(p)) {
            return Err(Error::Invalid(format!("points is {p}: it is from 2 to {MAX_POINTS}")));
        }
        let io = self.io.lock().unwrap();
        let held = |h: &History| h.series().iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        let known: Vec<String> = io.histories.values().flat_map(held).collect();
        if let Some(wanted) = &i.series {
            if let Some(n) = wanted.iter().find(|n| !known.contains(n)) {
                return Err(Error::NotFound(format!("{IO} keeps no series {n}: it keeps {}", known.join(", "))));
            }
        }
        let count = i.series.as_ref().map_or(known.len(), Vec::len).max(1);
        let budget = (MAX_POINTS / count).max(2);
        let points = Some(i.points.map_or(budget, |p| p.min(budget)));
        let (mut series, mut since, mut sequence) = (vec![], None::<u64>, io.counted.sequence);
        let mut first = true;
        for h in io.histories.values() {
            let chosen: Vec<String> = match &i.series {
                None => held(h),
                Some(wanted) => held(h).into_iter().filter(|n| wanted.contains(n)).collect(),
            };
            if chosen.is_empty() {
                continue;
            }
            let a = h.answer(IO, Some(&chosen), i.seconds, points, now).map_err(|r| match r {
                Refusal::Invalid(m) => Error::Invalid(m),
                Refusal::NotFound(m) => Error::NotFound(m),
            })?;
            if first {
                // Every disk's history folds in every reading of the history's clock: one sequence.
                sequence = a["sequence"].as_u64().unwrap_or(sequence);
                first = false;
            }
            if let Some(s) = a["since_ms"].as_u64() {
                since = Some(since.map_or(s, |t| t.min(s)));
            }
            if let Some(list) = a["series"].as_array() {
                series.extend(list.iter().cloned());
            }
        }
        Ok(json!({
            "schema": SCHEMA,
            "stream": IO,
            "sequence": sequence,
            "since_ms": since,
            "step_ms": self.config.history_step.as_millis() as u64,
            "series": series,
        }))
    }

    /// A stream was activated: it is given the present picture at once, so that its first sample is not
    /// the next change, or the next tick.
    pub async fn activated(&self, u: &impl Acts, stream: &str) -> Result<(), yoke_sdk::base::Error> {
        let Some(flag) = self.flag(stream) else { return Ok(()) };
        flag.store(true, Ordering::Relaxed);
        match stream {
            DEVICES => {
                let record = {
                    let d = self.devices.lock().unwrap();
                    (d.sequence > 0).then(|| d.record())
                };
                match record {
                    Some(r) => u.emit(DEVICES, r.to_string().into_bytes()).await,
                    None => self.refresh(u).await,
                }
            }
            USAGE => self.read_usage(u).await.map(|_| ()).or(Ok(())),
            _ => self.read_io(u).await.map(|_| ()).or(Ok(())),
        }
    }

    pub fn stopped(&self, stream: &str) {
        if let Some(flag) = self.flag(stream) {
            flag.store(false, Ordering::Relaxed);
        }
    }

    /// The devices as they stand, by their node or one of its links.
    fn resolve(snap: &Snapshot, device: &str) -> String {
        if snap.device(device).is_some() {
            return device.to_string();
        }
        match std::fs::canonicalize(device) {
            Ok(real) if snap.device(&real.to_string_lossy()).is_some() => real.to_string_lossy().into_owned(),
            _ => device.to_string(),
        }
    }

    /// The plan of an action, from a fresh reading.
    async fn plan(&self, mut action: Action) -> Result<(Action, guard::Plan), Error> {
        let b = self.udisks()?;
        if b.read_only() {
            return Err(Error::Storage(StorageError::Unsupported(format!(
                "the {} backend only reads: mounting, formatting and partitioning are UDisks2's, which this host does not run",
                b.name()
            ))));
        }
        let snap = b.snapshot().await?;
        let device = Self::resolve(&snap, action.device());
        match &mut action {
            Action::Mount { device: d, .. }
            | Action::Unmount { device: d }
            | Action::Unlock { device: d }
            | Action::Lock { device: d }
            | Action::Eject { device: d }
            | Action::PowerOff { device: d } => *d = device,
            Action::Format(r) => r.device = device,
            Action::CreatePartition(r) => r.device = device,
        }
        let plan = guard::plan(&snap, &b.swaps(), &self.config.policy, &action);
        Ok((action, plan))
    }

    /// Answers a question's payload.
    pub async fn answer(&self, u: &impl Acts, query: &str, payload: &[u8]) -> Result<Vec<u8>, Error> {
        let v = match query {
            DEVICES => {
                let _: NoInput = input(query, payload)?;
                self.udisks()?;
                if self.devices.lock().unwrap().sequence == 0 {
                    let _ = self.refresh(u).await;
                }
                let d = self.devices.lock().unwrap();
                if d.sequence == 0 {
                    return Err(Error::Storage(StorageError::Unavailable("UDisks2 has given no picture yet".into())));
                }
                d.record()
            }
            MOUNTS => {
                let i: MountsInput = input(query, payload)?;
                let mounts: Vec<_> = self.udisks()?.mounts()?.into_iter().filter(|m| i.all || !m.pseudo).collect();
                json!({ "schema": SCHEMA, "mounts": mounts })
            }
            USAGE => {
                let _: NoInput = input(query, payload)?;
                let last = {
                    let c = self.usage.lock().unwrap();
                    (self.flows(USAGE) && c.sequence > 0).then(|| c.record())
                };
                match last {
                    Some(r) => r,
                    None => self.read_usage(u).await?,
                }
            }
            IO => {
                let _: NoInput = input(query, payload)?;
                let last = {
                    let io = self.io.lock().unwrap();
                    (self.flows(IO) && io.counted.sequence > 0).then(|| io.counted.record())
                };
                match last {
                    Some(r) => r,
                    None => self.read_io(u).await?,
                }
            }
            HISTORY => {
                let i: HistoryInput = input(query, payload)?;
                self.history(i, now_ms())?
            }
            HEALTH => {
                let i: HealthInput = input(query, payload)?;
                let b = self.udisks()?;
                let drives: Vec<String> = b.snapshot().await?.drives.into_iter().map(|d| d.id).collect();
                let drives = match i.drive {
                    Some(d) if drives.contains(&d) => vec![d],
                    Some(d) => return Err(Error::Storage(StorageError::NotFound(format!("no drive {d}")))),
                    None => drives,
                };
                let mut health = Vec::with_capacity(drives.len());
                for d in &drives {
                    health.push(b.health(d).await?);
                }
                json!({ "schema": SCHEMA, "health": health })
            }
            PERMISSIONS => {
                let _: NoInput = input(query, payload)?;
                let b = self.udisks()?;
                json!({ "schema": SCHEMA, "backend": b.name(), "permissions": b.permissions().await? })
            }
            PLAN => {
                let r: Request = input(query, payload)?;
                let Some(verb) = r.action else {
                    return Err(Error::Invalid(
                        "the payload names no action: mount, unmount, unlock, lock, eject, power_off, format or create_partition".into(),
                    ));
                };
                if r.plan.is_some() || r.confirm.is_some() || r.passphrase.is_some() {
                    return Err(Error::Invalid("plan, confirm and passphrase belong to a command, not to its plan".into()));
                }
                let (action, plan) = self.plan(r.action(verb)?).await?;
                json!({
                    "schema": SCHEMA,
                    "action": verb,
                    "command": command_of(verb),
                    "device": action.device(),
                    "target": plan.target,
                    "allowed": plan.allowed(),
                    "digest": guard::digest(&action, &plan),
                    "confirm": plan.confirm,
                    "title": plan.title,
                    "steps": plan.steps,
                    "warnings": plan.warnings,
                    "blockers": plan.blockers,
                    "text": plan.text(),
                })
            }
            other => return Err(Error::Invalid(format!("{other} is not a question of {PLUGIN}"))),
        };
        Ok(v.to_string().into_bytes())
    }

    /// Carries a command out, and returns the line it is acknowledged with. The line names what was done
    /// and never what it was done with.
    pub async fn act(&self, command: &str, payload: &[u8]) -> Result<String, Error> {
        let Some(verb) = verb_of(command) else {
            return Err(Error::Invalid(format!("{command} is not a command of {PLUGIN}")));
        };
        let r: Request = input(command, payload)?;
        if r.action.is_some() {
            return Err(Error::Invalid(format!("action belongs to {PLAN}: the command {command} is the action")));
        }
        if !verb.destructive() && (r.plan.is_some() || r.confirm.is_some()) {
            return Err(Error::Invalid(format!("{command} takes no plan and no confirm")));
        }
        let passphrase = match (verb, &r.passphrase) {
            (Verb::Unlock, Some(p)) if !p.is_empty() => Some(p.clone()),
            (Verb::Unlock, _) => return Err(Error::Invalid(format!("{command} needs the passphrase"))),
            _ => None,
        };
        let (action, plan) = self.plan(r.action(verb)?).await?;
        if !plan.allowed() {
            return Err(Error::Refused(plan.blockers.join("; ")));
        }
        let device = action.device().to_string();
        if verb.destructive() {
            let Some(shown) = r.plan.as_deref().filter(|p| !p.is_empty()) else {
                return Err(Error::Invalid(format!("{command} carries the digest {PLAN} answered as plan, and the device's node as confirm")));
            };
            let now = guard::digest(&action, &plan);
            if now != shown {
                return Err(Error::Refused(format!(
                    "the plan is no longer the one shown ({shown}, now {now}): ask {PLAN} again, and confirm the new one"
                )));
            }
            if r.confirm.as_deref() != Some(device.as_str()) {
                return Err(Error::Refused(format!("the confirmation must be the device's node, {device}")));
            }
        }
        let b = self.udisks()?;
        let target = plan.target.as_str();
        Ok(match &action {
            Action::Mount { options, .. } => format!("{device} mounted at {}", b.mount(target, options.as_deref()).await?),
            Action::Unmount { .. } => {
                b.unmount(target).await?;
                format!("{device} unmounted")
            }
            Action::Unlock { .. } => {
                let clear = b.unlock(target, passphrase.as_ref().expect("an unlock carries its passphrase")).await?;
                format!("{device} unlocked, as {clear}")
            }
            Action::Lock { .. } => {
                b.lock(target).await?;
                format!("{target} locked")
            }
            Action::Eject { .. } => {
                b.eject(target).await?;
                format!("the drive of {device} ejected")
            }
            Action::PowerOff { .. } => {
                b.power_off(target).await?;
                format!("the drive of {device} powered off: it can be unplugged")
            }
            Action::Format(f) => {
                b.format(f).await?;
                let label = f.label.as_ref().map(|l| format!(", labelled \"{l}\"")).unwrap_or_default();
                format!("{device} formatted as {}{label}", f.fstype)
            }
            Action::CreatePartition(p) => format!("{} created on {device}", b.create_partition(p).await?),
        })
    }
}

/// Answers a question or carries a command out, and says so on the Session.
pub async fn handle(u: &impl Acts, event: &Event, s: &Storage) -> Result<(), yoke_sdk::base::Error> {
    match event {
        Event::Question(q) if QUERIES.contains(&q.r#type.as_str()) => match s.answer(u, &q.r#type, &q.payload).await {
            Ok(answer) => u.answer(q, answer).await,
            Err(e) => u.fail(q, code(&e), &message(&e)).await,
        },
        Event::Command(c) if COMMANDS.contains(&c.r#type.as_str()) => {
            let job = s.act(&c.r#type, &c.payload);
            tokio::pin!(job);
            match tokio::time::timeout(COMMAND_WAIT, &mut job).await {
                Ok(Ok(line)) => u.ack(c, Outcome::Done, &line).await,
                Ok(Err(e)) => u.ack(c, Outcome::Failed, &format!("{}: {}", code(&e), message(&e))).await,
                Err(_) => {
                    let line = format!("still running after {} s: {JOB_FINISHED} says how it ends", COMMAND_WAIT.as_secs());
                    u.ack(c, Outcome::Accepted, &line).await?;
                    let (line, severity, failed) = match job.await {
                        Ok(line) => (line, 10, None),
                        Err(e) => (format!("{}: {}", code(&e), message(&e)), 50, Some(code(&e))),
                    };
                    let detail = json!({ "schema": SCHEMA, "line": line, "command": c.r#type, "command_id": c.id, "failed": failed });
                    u.report(JOB_FINISHED, severity, &line, detail).await
                }
            }
        }
        _ => Ok(()),
    }
}
