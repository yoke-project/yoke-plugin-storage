//! The Plugin against a UDisks2 that is not there: a fake backend stands in for it, and a recorder for
//! the Core. Nothing here touches a device of the host: every change is made to the fake's own picture.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use storage::backend::*;
use storage::guard::Policy;
use storage::plugin::*;
use tokio::sync::broadcast;
use yoke_sdk::plugin::{Command, Event, Outcome, Question};

const PASSPHRASE: &str = "correct horse battery staple";

fn drive(id: &str, removable: bool) -> Drive {
    Drive {
        id: id.into(),
        vendor: "ACME".into(),
        model: id.to_uppercase(),
        size: 8_000_000_000,
        removable,
        ejectable: removable,
        can_power_off: removable,
        media_available: true,
        ..Default::default()
    }
}

fn device(path: &str, kind: Kind, parent: Option<&str>, drive: &str, removable: bool) -> BlockDevice {
    let mut d = BlockDevice::new(path, kind);
    d.size = if parent.is_some() { 1_000_000_000 } else { 8_000_000_000 };
    d.parent = parent.map(String::from);
    d.drive = Some(drive.into());
    d.removable = removable;
    d.hint_system = !removable;
    d
}

fn filesystem(mut d: BlockDevice, fstype: &str) -> BlockDevice {
    d.usage = Some(if fstype == "crypto_LUKS" { "crypto" } else { "filesystem" }.into());
    d.fstype = Some(fstype.into());
    d
}

/// A laptop: an NVMe disk holding the system, and four sticks. /dev/sdb1 is mounted; /dev/sdc is empty,
/// with a GPT; /dev/sdd1 is an unmounted ext4, /dev/sdd2 one polkit will not mount, /dev/sdd3 a locked
/// LUKS volume; /dev/sde is a stick whose format takes a minute.
fn host() -> Snapshot {
    let nvme = {
        let mut d = device("/dev/nvme0n1", Kind::Disk, None, "nvme", false);
        d.partition_table = Some("gpt".into());
        d
    };
    let mut esp = filesystem(device("/dev/nvme0n1p1", Kind::Partition, Some("/dev/nvme0n1"), "nvme", false), "vfat");
    esp.partition_type = Some("c12a7328-f81f-11d2-ba4b-00a0c93ec93b".into());
    esp.mountpoints = vec!["/boot/efi".into()];
    let mut root = filesystem(device("/dev/nvme0n1p2", Kind::Partition, Some("/dev/nvme0n1"), "nvme", false), "ext4");
    root.mountpoints = vec!["/".into()];
    let mut sdb = device("/dev/sdb", Kind::Disk, None, "stick", true);
    sdb.partition_table = Some("dos".into());
    let mut sdb1 = filesystem(device("/dev/sdb1", Kind::Partition, Some("/dev/sdb"), "stick", true), "vfat");
    sdb1.label = Some("STICK".into());
    sdb1.mountpoints = vec!["/run/media/u/STICK".into()];
    let mut sdc = device("/dev/sdc", Kind::Disk, None, "empty", true);
    sdc.partition_table = Some("gpt".into());
    let mut sdd = device("/dev/sdd", Kind::Disk, None, "other", true);
    sdd.partition_table = Some("gpt".into());
    let sdd1 = filesystem(device("/dev/sdd1", Kind::Partition, Some("/dev/sdd"), "other", true), "ext4");
    let sdd2 = filesystem(device("/dev/sdd2", Kind::Partition, Some("/dev/sdd"), "other", true), "ext4");
    let sdd3 = filesystem(device("/dev/sdd3", Kind::Partition, Some("/dev/sdd"), "other", true), "crypto_LUKS");
    let sde = device("/dev/sde", Kind::Disk, None, "slow", true);
    Snapshot {
        drives: vec![drive("empty", true), drive("nvme", false), drive("other", true), drive("slow", true), drive("stick", true)],
        devices: vec![nvme, esp, root, sdb, sdb1, sdc, sdd, sdd1, sdd2, sdd3, sde],
    }
}

struct Fake {
    picture: Mutex<Snapshot>,
    stats: Mutex<Vec<DiskStat>>,
    space: Mutex<HashMap<String, Space>>,
    /// What was done to the fake, one line each.
    done: Mutex<Vec<String>>,
    /// Every passphrase it was handed.
    handed: Mutex<Vec<String>>,
    changed: broadcast::Sender<()>,
}

impl Fake {
    fn new() -> Arc<Fake> {
        Arc::new(Fake {
            picture: Mutex::new(host()),
            stats: Mutex::new(vec![stat("nvme0n1", 0, 0), stat("loop0", 0, 0)]),
            space: Mutex::new(HashMap::new()),
            done: Mutex::new(vec![]),
            handed: Mutex::new(vec![]),
            changed: broadcast::channel(4).0,
        })
    }

    fn with(&self, f: impl FnOnce(&mut Snapshot)) {
        f(&mut self.picture.lock().unwrap());
    }

    fn done(&self) -> Vec<String> {
        self.done.lock().unwrap().clone()
    }

    fn did(&self, line: String) {
        self.done.lock().unwrap().push(line);
    }
}

fn stat(name: &str, sectors: u64, io_ms: u64) -> DiskStat {
    // The disks whole of the cases; a partition (`nvme0n1p1`), a volume (`dm-0`) and a loop device are not.
    let disk = matches!(name, "nvme0n1" | "sda" | "sdb");
    DiskStat { name: name.into(), reads: sectors / 8, sectors_read: sectors, writes: 0, sectors_written: sectors / 2, in_flight: 1, io_ms, disk }
}

#[async_trait]
impl StorageBackend for Fake {
    async fn snapshot(&self) -> Result<Snapshot, StorageError> {
        Ok(self.picture.lock().unwrap().clone())
    }
    async fn health(&self, drive: &str) -> Result<Health, StorageError> {
        Ok(match drive {
            "nvme" => Health {
                drive: drive.into(),
                available: true,
                reason: String::new(),
                source: "nvme".into(),
                passed: Some(true),
                temperature_c: Some(41.0),
                power_on_hours: Some(1200),
                bad_sectors: None,
                ..Default::default()
            },
            _ => Health::unavailable(drive, "UDisks2 reads no self-assessment from this drive"),
        })
    }
    async fn permissions(&self) -> Result<Vec<Permission>, StorageError> {
        Ok(vec![
            Permission { action: "org.freedesktop.udisks2.filesystem-mount".into(), result: "yes".into() },
            Permission { action: "org.freedesktop.udisks2.modify-device".into(), result: "auth".into() },
        ])
    }
    fn mounts(&self) -> Result<Vec<MountEntry>, StorageError> {
        let mut out: Vec<MountEntry> = vec![];
        for d in &self.picture.lock().unwrap().devices {
            for mp in &d.mountpoints {
                out.push(MountEntry {
                    source: d.path.clone(),
                    mountpoint: mp.clone(),
                    fstype: d.fstype.clone().unwrap_or_default(),
                    options: "rw,relatime".into(),
                    root: "/".into(),
                    read_only: false,
                    pseudo: false,
                });
            }
        }
        let other = |source: &str, mp: &str, fstype: &str, read_only: bool, pseudo: bool| MountEntry {
            source: source.into(),
            mountpoint: mp.into(),
            fstype: fstype.into(),
            options: if read_only { "ro" } else { "rw" }.into(),
            root: "/".into(),
            read_only,
            pseudo,
        };
        out.push(other("/dev/loop0", "/snap/core/1", "squashfs", true, false));
        // The stick's filesystem again, bound elsewhere: one filesystem, two places.
        if out.iter().any(|m| m.source == "/dev/sdb1") {
            out.push(other("/dev/sdb1", "/srv/bound", "vfat", false, false));
        }
        out.push(other("proc", "/proc", "proc", false, true));
        Ok(out)
    }
    fn swaps(&self) -> Vec<String> {
        vec![]
    }
    fn diskstats(&self) -> Result<Vec<DiskStat>, StorageError> {
        Ok(self.stats.lock().unwrap().clone())
    }
    fn space(&self, mountpoint: &str) -> Option<Space> {
        let set = self.space.lock().unwrap().get(mountpoint).copied();
        Some(set.unwrap_or(if mountpoint.starts_with("/snap") {
            Space { total: 100, used: 100, free: 0 }
        } else {
            Space { total: 1000, used: 500, free: 500 }
        }))
    }
    async fn mount(&self, device: &str, options: Option<&str>) -> Result<String, StorageError> {
        if device == "/dev/sdd2" {
            return Err(StorageError::PermissionDenied("Not authorized to perform operation".into()));
        }
        let at = format!("/run/media/u/{}", device.rsplit('/').next().unwrap());
        self.with(|s| s.devices.iter_mut().find(|d| d.path == device).unwrap().mountpoints = vec![at.clone()]);
        self.did(format!("mount {device} {}", options.unwrap_or("-")));
        Ok(at)
    }
    async fn unmount(&self, device: &str) -> Result<(), StorageError> {
        self.with(|s| s.devices.iter_mut().find(|d| d.path == device).unwrap().mountpoints.clear());
        self.did(format!("unmount {device}"));
        Ok(())
    }
    async fn unlock(&self, device: &str, passphrase: &Secret) -> Result<String, StorageError> {
        self.handed.lock().unwrap().push(passphrase.expose().to_string());
        if passphrase.expose() != PASSPHRASE {
            return Err(StorageError::Bus(format!("Error unlocking {device}: Failed to activate device: Operation not permitted")));
        }
        self.with(|s| {
            s.devices.iter_mut().find(|d| d.path == device).unwrap().cleartext = Some("/dev/dm-0".into());
            let mut clear = filesystem(BlockDevice::new("/dev/dm-0", Kind::Crypt), "ext4");
            clear.parent = Some(device.into());
            s.devices.push(clear);
        });
        self.did(format!("unlock {device}"));
        Ok("/dev/dm-0".into())
    }
    async fn lock(&self, device: &str) -> Result<(), StorageError> {
        self.with(|s| {
            s.devices.retain(|d| d.path != "/dev/dm-0");
            s.devices.iter_mut().find(|d| d.path == device).unwrap().cleartext = None;
        });
        self.did(format!("lock {device}"));
        Ok(())
    }
    async fn eject(&self, device: &str) -> Result<(), StorageError> {
        self.did(format!("eject {device}"));
        Ok(())
    }
    async fn power_off(&self, device: &str) -> Result<(), StorageError> {
        self.with(|s| {
            let id = s.device(device).unwrap().drive.clone();
            s.drives.retain(|d| Some(&d.id) != id.as_ref());
            s.devices.retain(|d| d.drive != id);
        });
        self.did(format!("power-off {device}"));
        Ok(())
    }
    async fn format(&self, r: &FormatRequest) -> Result<(), StorageError> {
        if r.device == "/dev/sde" {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        self.did(format!("format {} {} {}", r.device, r.fstype, r.label.clone().unwrap_or_default()));
        Ok(())
    }
    async fn create_partition(&self, r: &PartitionRequest) -> Result<String, StorageError> {
        self.did(format!("partition {} size={}", r.device, r.size));
        Ok(format!("{}1", r.device))
    }
    fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changed.subscribe()
    }
}

/// Stands in for the Core: one line for everything the Plugin says.
#[derive(Default)]
struct Core {
    said: Mutex<Vec<String>>,
}

impl Core {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.said.lock().unwrap())
    }
    fn push(&self, line: String) -> Result<(), yoke_sdk::base::Error> {
        self.said.lock().unwrap().push(line);
        Ok(())
    }
}

impl Acts for Core {
    async fn answer(&self, _q: &Question, payload: Vec<u8>) -> Result<(), yoke_sdk::base::Error> {
        self.push(format!("answer {}", String::from_utf8_lossy(&payload)))
    }
    async fn fail(&self, _q: &Question, code: &str, message: &str) -> Result<(), yoke_sdk::base::Error> {
        self.push(format!("fail {code}: {message}"))
    }
    async fn ack(&self, _c: &Command, outcome: Outcome, line: &str) -> Result<(), yoke_sdk::base::Error> {
        self.push(format!("ack {outcome:?}: {line}"))
    }
    async fn report(&self, occurrence: &str, severity: u8, line: &str, detail: Value) -> Result<(), yoke_sdk::base::Error> {
        assert_eq!(detail["line"], line, "the detail carries the line a client reads");
        assert_eq!(detail["schema"], SCHEMA);
        self.push(format!("report {occurrence} {severity}: {line}"))
    }
    async fn emit(&self, stream: &str, payload: Vec<u8>) -> Result<(), yoke_sdk::base::Error> {
        self.push(format!("emit {stream} {}", String::from_utf8_lossy(&payload)))
    }
}

fn question(r#type: &str, payload: &str) -> Event {
    Event::Question(Question { id: "q-1".into(), r#type: r#type.into(), payload: payload.as_bytes().to_vec() })
}

fn command(r#type: &str, payload: &str) -> Event {
    Event::Command(Command { id: "c-1".into(), r#type: r#type.into(), payload: payload.as_bytes().to_vec() })
}

/// The JSON after the first `skip` words of a line.
fn json_of(line: &str, skip: usize) -> Value {
    serde_json::from_str(line.splitn(skip + 1, ' ').nth(skip).unwrap()).unwrap_or_else(|e| panic!("{e}: {line}"))
}

fn storage(fake: &Arc<Fake>) -> Arc<Storage> {
    Storage::new(Ok(fake.clone()), Config::default())
}

async fn ask(core: &Core, s: &Storage, r#type: &str, payload: &str) -> Value {
    handle(core, &question(r#type, payload), s).await.unwrap();
    let said = core.take();
    let answer = said.iter().find(|l| l.starts_with("answer ")).unwrap_or_else(|| panic!("{type} is not answered: {said:?}"));
    json_of(answer, 1)
}

async fn tell(core: &Core, s: &Storage, r#type: &str, payload: Value) -> String {
    handle(core, &command(r#type, &payload.to_string()), s).await.unwrap();
    let said = core.take();
    said.into_iter().find(|l| l.starts_with("ack ")).expect("a command is acknowledged")
}

#[test]
fn the_manifest_kept_is_the_manifest_declared() {
    assert_eq!(declaration().manifest(), include_str!("../com.yoke.storage.yaml"));
}

#[test]
fn every_object_declared_has_one_capability() {
    let d = declaration();
    assert_eq!(d.capabilities.len(), d.queries.len() + d.commands.len() + d.streams.len() + d.occurrences.len());
}

#[test]
fn the_application_sets_the_rates_the_threshold_and_the_devices() {
    let args: Vec<String> = ["--io-interval-ms", "500", "--protect", "/dev/sda*", "--space-low-percent", "200", "--allow", "/dev/sd*", "--loud"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (c, unread) = Config::from_args(&args);
    assert_eq!(c.io_interval, Duration::from_millis(500));
    assert_eq!(c.space_low_percent, 10, "out of range: left at its default");
    assert_eq!(c.policy, Policy { allow: vec!["/dev/sd*".into()], protect: vec!["/dev/sda*".into()] });
    assert_eq!(unread.len(), 2, "{unread:?}");
}

#[tokio::test]
async fn the_devices_are_counted_once_per_change_and_a_late_interface_holds_the_present() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    s.refresh(&core).await.unwrap();
    assert!(core.take().is_empty(), "the first picture reports nothing on a healthy host");
    let a = ask(&core, &s, DEVICES, "").await;
    assert_eq!(a["sequence"], 1);
    assert_eq!(a["drives"].as_array().unwrap().len(), 5);
    assert_eq!(a["devices"][4]["path"], "/dev/sdb1");
    assert_eq!(a["devices"][4]["mountpoints"][0], "/run/media/u/STICK");

    // Nothing changed: nothing is counted.
    s.refresh(&core).await.unwrap();
    assert_eq!(ask(&core, &s, DEVICES, "{}").await["sequence"], 1);

    // An interface that attaches late: the stream gives the present at once, with the same sequence.
    s.activated(&core, DEVICES).await.unwrap();
    assert_eq!(json_of(&core.take()[0], 2)["sequence"], 1);
    fake.with(|p| p.drives.push(drive("new", true)));
    s.refresh(&core).await.unwrap();
    let said = core.take();
    assert_eq!(json_of(&said[0], 2)["sequence"], 2);
    assert_eq!(said[1], format!("report {DRIVE_ADDED} 10: attached: ACME NEW, 8.0 GB"));
    s.stopped(DEVICES);
    fake.with(|p| p.drives.retain(|d| d.id != "new"));
    s.refresh(&core).await.unwrap();
    let said = core.take();
    assert_eq!(said, [format!("report {DRIVE_REMOVED} 10: removed: ACME NEW")], "counted, not emitted");
    assert_eq!(ask(&core, &s, DEVICES, "").await["sequence"], 3);
}

#[tokio::test]
async fn mounts_removals_and_a_failing_drive_are_reported() {
    let (fake, core) = (Fake::new(), Core::default());
    fake.with(|p| p.drives.iter_mut().find(|d| d.id == "nvme").unwrap().failing = Some(true));
    let s = storage(&fake);
    s.refresh(&core).await.unwrap();
    assert_eq!(core.take(), [format!("report {DRIVE_FAILING} 70: the drive ACME NVME says it is failing: copy what it holds elsewhere")]);
    assert_eq!(s.health().0, 40);

    fake.with(|p| p.devices.iter_mut().find(|d| d.path == "/dev/sdd1").unwrap().mountpoints = vec!["/mnt/d".into()]);
    s.refresh(&core).await.unwrap();
    assert_eq!(core.take(), [format!("report {MOUNTED} 10: /dev/sdd1 mounted at /mnt/d")]);

    // Pulled out while mounted: both said, the removal louder.
    fake.with(|p| {
        p.drives.retain(|d| d.id != "other");
        p.devices.retain(|d| d.drive.as_deref() != Some("other"));
    });
    s.refresh(&core).await.unwrap();
    let said = core.take();
    assert!(said.contains(&format!("report {DRIVE_REMOVED} 30: removed while mounted: ACME OTHER (/mnt/d)")), "{said:?}");
    assert!(said.contains(&format!("report {UNMOUNTED} 10: /dev/sdd1 unmounted from /mnt/d")), "{said:?}");
}

#[tokio::test]
async fn the_mount_table_leaves_the_pseudo_filesystems_out_unless_all() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    let some = ask(&core, &s, MOUNTS, "").await["mounts"].as_array().unwrap().len();
    let all = ask(&core, &s, MOUNTS, r#"{"all":true}"#).await["mounts"].as_array().unwrap().len();
    assert_eq!((some, all), (5, 6));
}

#[tokio::test]
async fn the_space_is_read_when_asked_and_a_low_one_reported_once() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    fake.space.lock().unwrap().insert("/run/media/u/STICK".into(), Space { total: 1_000_000_000, used: 950_000_000, free: 50_000_000 });
    handle(&core, &question(USAGE, ""), &s).await.unwrap();
    let said = core.take();
    assert_eq!(said[0], format!("report {SPACE_LOW} 50: /run/media/u/STICK is low on space: 5% free, 50.0 MB of 1.0 GB"));
    let a = json_of(&said[1], 1);
    assert_eq!(a["sequence"], 1);
    let fs = a["filesystems"].as_array().unwrap();
    assert_eq!(fs.len(), 4, "the pseudo filesystems are not there, and a filesystem bound twice is one: {fs:?}");
    let stick = fs.iter().find(|f| f["device"] == "/dev/sdb1").unwrap();
    assert_eq!(stick["mountpoints"], json!(["/run/media/u/STICK", "/srv/bound"]));
    assert!(fs.iter().any(|f| f["mountpoint"] == "/snap/core/1" && f["read_only"] == true), "full by design, and not reported");

    // Still low: counted again, not reported again.
    assert_eq!(ask(&core, &s, USAGE, "").await["sequence"], 2);
    // While the stream flows, a reading is emitted and a question answers the last one.
    s.activated(&core, USAGE).await.unwrap();
    assert_eq!(json_of(&core.take()[0], 2)["sequence"], 3);
    assert_eq!(ask(&core, &s, USAGE, "").await["sequence"], 3);
    // Freed, then low again: reported again.
    fake.space.lock().unwrap().insert("/run/media/u/STICK".into(), Space { total: 1000, used: 100, free: 900 });
    s.read_usage(&core).await.unwrap();
    fake.space.lock().unwrap().insert("/run/media/u/STICK".into(), Space { total: 1000, used: 990, free: 10 });
    s.read_usage(&core).await.unwrap();
    let said = core.take();
    assert_eq!(said.iter().filter(|l| l.starts_with(&format!("report {SPACE_LOW}"))).count(), 1, "{said:?}");
    assert_eq!(said.iter().filter(|l| l.starts_with(&format!("emit {USAGE}"))).count(), 2);
}

#[tokio::test]
async fn the_io_is_measured_from_one_reading_to_the_next() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    let first = ask(&core, &s, IO, "").await;
    assert_eq!((first["sequence"].clone(), first["interval_ms"].clone()), (json!(1), Value::Null));
    assert!(first["devices"].as_array().unwrap().is_empty(), "nothing to be measured from");
    *fake.stats.lock().unwrap() = vec![stat("nvme0n1", 4096, 100), stat("loop0", 8, 0)];
    s.activated(&core, IO).await.unwrap();
    let frame = json_of(&core.take()[0], 2);
    assert_eq!(frame["sequence"], 2);
    assert!(frame["interval_ms"].as_u64().is_some());
    let devices = frame["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1, "a loop device is left out");
    assert_eq!(devices[0]["device"], "/dev/nvme0n1");
    assert!(devices[0]["read_bps"].as_f64().unwrap() > 0.0);
    assert_eq!(ask(&core, &s, IO, "").await["sequence"], 2, "while it flows, the last reading");
}

#[tokio::test]
async fn health_and_permissions_are_answered() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    let all = ask(&core, &s, HEALTH, "").await;
    assert_eq!(all["health"].as_array().unwrap().len(), 5);
    let one = ask(&core, &s, HEALTH, r#"{"drive":"nvme"}"#).await;
    assert_eq!(one["health"][0]["temperature_c"], 41.0);
    handle(&core, &question(HEALTH, r#"{"drive":"nope"}"#), &s).await.unwrap();
    assert_eq!(core.take(), ["fail not_found: no drive nope"]);
    let p = ask(&core, &s, PERMISSIONS, "").await;
    assert_eq!(p["permissions"][1]["result"], "auth");
}

#[tokio::test]
async fn a_plan_is_a_dry_run_that_says_what_and_why_not() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    let p = ask(&core, &s, PLAN, r#"{"action":"format","device":"/dev/sdc","fstype":"ext4","label":"DATA"}"#).await;
    assert_eq!((p["allowed"].clone(), p["command"].clone(), p["confirm"].clone()), (json!(true), json!(FORMAT), json!("/dev/sdc")));
    assert_eq!(p["digest"].as_str().unwrap().len(), 16);
    assert!(p["text"].as_str().unwrap().contains("everything on the device is lost"));
    let p = ask(&core, &s, PLAN, r#"{"action":"format","device":"/dev/nvme0n1p2","fstype":"ext4"}"#).await;
    assert_eq!(p["allowed"], false);
    assert!(p["blockers"].to_string().contains("holds the system's /"), "{p}");
    let p = ask(&core, &s, PLAN, r#"{"action":"unmount","device":"/dev/sdb1"}"#).await;
    assert_eq!((p["allowed"].clone(), p["confirm"].clone()), (json!(true), json!("")));
    for bad in [
        "",
        r#"{"device":"/dev/sdc"}"#,
        r#"{"action":"format","device":"/dev/sdc"}"#,
        r#"{"action":"eject","device":"/dev/sdc","fstype":"ext4"}"#,
        r#"{"action":"wipe","device":"/dev/sdc"}"#,
        r#"{"action":"unlock","device":"/dev/sdd3","passphrase":"x"}"#,
        r#"{"action":"eject"}"#,
    ] {
        handle(&core, &question(PLAN, bad), &s).await.unwrap();
        let said = core.take();
        assert!(said[0].starts_with("fail invalid: "), "{bad}: {said:?}");
    }
    assert!(fake.done().is_empty(), "a plan never changes anything");
}

#[tokio::test]
async fn the_plain_commands_are_carried_out_and_acknowledged_done() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    let said = [
        tell(&core, &s, MOUNT, json!({"device":"/dev/sdd1","options":"ro,noexec"})).await,
        tell(&core, &s, UNMOUNT, json!({"device":"/dev/sdb1"})).await,
        tell(&core, &s, UNLOCK, json!({"device":"/dev/sdd3","passphrase":PASSPHRASE})).await,
        tell(&core, &s, LOCK, json!({"device":"/dev/dm-0"})).await,
        tell(&core, &s, EJECT, json!({"device":"/dev/sdc"})).await,
        tell(&core, &s, POWER_OFF, json!({"device":"/dev/sdb"})).await,
    ];
    assert_eq!(said, [
        "ack Done: /dev/sdd1 mounted at /run/media/u/sdd1",
        "ack Done: /dev/sdb1 unmounted",
        "ack Done: /dev/sdd3 unlocked, as /dev/dm-0",
        "ack Done: /dev/sdd3 locked",
        "ack Done: the drive of /dev/sdc ejected",
        "ack Done: the drive of /dev/sdb powered off: it can be unplugged",
    ]);
    assert_eq!(fake.done(), ["mount /dev/sdd1 ro,noexec", "unmount /dev/sdb1", "unlock /dev/sdd3", "lock /dev/sdd3", "eject /dev/sdc", "power-off /dev/sdb"]);
}

#[tokio::test]
async fn a_refusal_a_denial_or_a_bad_payload_is_acknowledged_failed() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    assert_eq!(tell(&core, &s, MOUNT, json!({"device":"/dev/sdb1"})).await, "ack Failed: refused: it is mounted already, at /run/media/u/STICK");
    assert_eq!(tell(&core, &s, MOUNT, json!({"device":"/dev/sdd2"})).await, "ack Failed: permission_denied: Not authorized to perform operation");
    assert!(tell(&core, &s, UNMOUNT, json!({"device":"/dev/nvme0n1p2"})).await.starts_with("ack Failed: refused: / is the system's"));
    assert!(tell(&core, &s, POWER_OFF, json!({"device":"/dev/nvme0n1"})).await.starts_with("ack Failed: refused: the drive is not removable"));
    assert!(tell(&core, &s, EJECT, json!({"device":"/dev/sdb"})).await.contains("/dev/sdb1 is mounted at /run/media/u/STICK"));
    assert_eq!(tell(&core, &s, LOCK, json!({"device":"/dev/sdd3"})).await, "ack Failed: refused: it is locked already");
    for bad in [json!({}), json!({"device":"/dev/sdd1","fstype":"ext4"}), json!({"device":"/dev/sdd1","action":"mount"}), json!({"device":"/dev/sdd1","confirm":"/dev/sdd1"}), json!({"device":"/dev/sdd1","bogus":1})] {
        let got = tell(&core, &s, MOUNT, bad.clone()).await;
        assert!(got.starts_with("ack Failed: invalid: "), "{bad}: {got}");
    }
    assert!(fake.done().is_empty());
}

#[tokio::test]
async fn the_application_protects_a_device_and_allows_a_fixed_one() {
    let fake = Fake::new();
    let core = Core::default();
    let args: Vec<String> = ["--protect", "/dev/sdd*", "--allow", "/dev/sd*"].iter().map(|s| s.to_string()).collect();
    let s = Storage::new(Ok(fake.clone()), Config::from_args(&args).0);
    assert_eq!(tell(&core, &s, MOUNT, json!({"device":"/dev/sdd1"})).await, "ack Failed: refused: /dev/sdd1 is protected by the application");
    assert_eq!(
        tell(&core, &s, MOUNT, json!({"device":"/dev/nvme0n1p1"})).await,
        "ack Failed: refused: it is mounted already, at /boot/efi; /dev/nvme0n1p1 is not among the devices the application allows"
    );
    assert!(fake.done().is_empty());
}

/// A destructive command, as planned and confirmed.
async fn planned(core: &Core, s: &Storage, action: &str, request: Value) -> Value {
    let mut asked = request.clone();
    asked["action"] = action.into();
    let p = ask(core, s, PLAN, &asked.to_string()).await;
    let mut c = request;
    c["plan"] = p["digest"].clone();
    c["confirm"] = p["confirm"].clone();
    c
}

#[tokio::test]
async fn a_format_or_a_partition_is_carried_out_only_as_planned_and_confirmed() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    let request = json!({"device":"/dev/sdc","fstype":"vfat","label":"STICK"});
    let c = planned(&core, &s, "format", request.clone()).await;

    assert!(tell(&core, &s, FORMAT, request.clone()).await.starts_with("ack Failed: invalid: storage.format carries the digest"));
    let mut tampered = c.clone();
    tampered["plan"] = "0000000000000000".into();
    assert!(tell(&core, &s, FORMAT, tampered).await.starts_with("ack Failed: refused: the plan is no longer the one shown"));
    // A plan made for another filesystem is another plan.
    let ext4 = planned(&core, &s, "format", json!({"device":"/dev/sdc","fstype":"ext4","label":"STICK"})).await;
    let mut other = c.clone();
    other["plan"] = ext4["plan"].clone();
    assert!(tell(&core, &s, FORMAT, other).await.starts_with("ack Failed: refused: the plan is no longer"));
    for wrong in ["", "sdc", "/dev/sdc ", "/dev/sdb"] {
        let mut w = c.clone();
        w["confirm"] = wrong.into();
        assert_eq!(tell(&core, &s, FORMAT, w).await, "ack Failed: refused: the confirmation must be the device's node, /dev/sdc", "{wrong:?}");
    }
    assert!(fake.done().is_empty(), "nothing was formatted so far");
    assert_eq!(tell(&core, &s, FORMAT, c).await, "ack Done: /dev/sdc formatted as vfat, labelled \"STICK\"");

    let c = planned(&core, &s, "create_partition", json!({"device":"/dev/sdc","size":1048576,"name":"p1"})).await;
    assert_eq!(tell(&core, &s, PARTITION_CREATE, c).await, "ack Done: /dev/sdc1 created on /dev/sdc");

    // A fixed disk, which the application has not named: refused, whatever the digest.
    let c = planned(&core, &s, "format", json!({"device":"/dev/nvme0n1","fstype":"ext4"})).await;
    let got = tell(&core, &s, FORMAT, c).await;
    assert!(got.starts_with("ack Failed: refused: ") && got.contains("fixed disk"), "{got}");
    assert_eq!(fake.done(), ["format /dev/sdc vfat STICK", "partition /dev/sdc size=1048576"]);
}

#[tokio::test]
async fn a_passphrase_is_handed_on_and_written_nowhere() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    let wrong = "hunter2-wrong";
    let mut lines = vec![
        tell(&core, &s, UNLOCK, json!({"device":"/dev/sdd3","passphrase":wrong})).await,
        tell(&core, &s, UNLOCK, json!({"device":"/dev/sdd3","passphrase":wrong,"bogus":true})).await,
        tell(&core, &s, UNLOCK, json!({"device":"/dev/sdd1","passphrase":wrong})).await,
        tell(&core, &s, UNLOCK, json!({"device":"/dev/sdd3"})).await,
    ];
    handle(&core, &command(UNLOCK, &format!("{{\"device\":\"/dev/sdd3\",\"passphrase\":\"{wrong}")), &s).await.unwrap();
    lines.extend(core.take());
    handle(&core, &question(PLAN, &format!(r#"{{"action":"unlock","device":"/dev/sdd3","passphrase":"{wrong}"}}"#)), &s).await.unwrap();
    lines.extend(core.take());
    lines.push(tell(&core, &s, UNLOCK, json!({"device":"/dev/sdd3","passphrase":PASSPHRASE})).await);
    for l in &lines {
        assert!(!l.contains(wrong) && !l.contains(PASSPHRASE), "a secret was written: {l}");
    }
    assert!(lines[0].starts_with("ack Failed: backend: Error unlocking /dev/sdd3"), "{}", lines[0]);
    assert!(lines[1].starts_with("ack Failed: invalid: the payload is not what storage.unlock takes"), "{}", lines[1]);
    assert_eq!(lines[2], "ack Failed: refused: the device is not encrypted");
    assert_eq!(lines[3], "ack Failed: invalid: storage.unlock needs the passphrase");
    assert_eq!(lines.last().unwrap(), "ack Done: /dev/sdd3 unlocked, as /dev/dm-0");
    assert_eq!(*fake.handed.lock().unwrap(), [wrong, PASSPHRASE], "handed to UDisks2 only when the plan allows it");
    assert_eq!(format!("{:?}", Secret::new(PASSPHRASE)), "<secret>");
}

#[tokio::test(start_paused = true)]
async fn a_command_still_running_is_acknowledged_accepted_and_its_end_reported() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    let c = planned(&core, &s, "format", json!({"device":"/dev/sde","fstype":"exfat"})).await;
    handle(&core, &command(FORMAT, &c.to_string()), &s).await.unwrap();
    let said = core.take();
    assert_eq!(said[0], format!("ack Accepted: still running after 25 s: {JOB_FINISHED} says how it ends"));
    assert_eq!(said[1], format!("report {JOB_FINISHED} 10: /dev/sde formatted as exfat"));
}

#[tokio::test]
async fn without_udisks_every_question_and_command_is_failed_with_the_reason() {
    let core = Core::default();
    // The history kept, so that it is offered too: one the application keeps none of is unsupported first.
    let config = Config { history_seconds: 3600, ..Default::default() };
    let s = Storage::new(Err(StorageError::Unavailable("UDisks2 does not answer".into())), config);
    s.refresh(&core).await.unwrap();
    for q in QUERIES {
        handle(&core, &question(q, if q == PLAN { r#"{"action":"mount","device":"/dev/sdb1"}"# } else { "" }), &s).await.unwrap();
    }
    for c in COMMANDS {
        handle(&core, &command(c, r#"{"device":"/dev/sdb1"}"#), &s).await.unwrap();
    }
    let said = core.take();
    assert_eq!(said.len(), QUERIES.len() + COMMANDS.len());
    for l in &said[..QUERIES.len()] {
        assert_eq!(l, "fail unavailable: UDisks2 does not answer");
    }
    for l in &said[QUERIES.len()..] {
        assert!(l.starts_with("ack Failed: "), "{l}");
    }
    assert_eq!(s.health().0, 50);
}

#[tokio::test]
async fn an_undeclared_question_or_command_is_left_alone() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    handle(&core, &question(FORMAT, ""), &s).await.unwrap();
    handle(&core, &command("storage.wipe", r#"{"device":"/dev/sdc"}"#), &s).await.unwrap();
    handle(&core, &command(DEVICES, ""), &s).await.unwrap();
    assert!(core.take().is_empty());
    assert!(fake.done().is_empty());
}

/// The kernel backend on a tree of its own: one USB stick, one partition, nothing mounted.
#[tokio::test]
async fn with_no_udisks2_the_kernel_is_read_and_every_change_is_unsupported() {
    use storage::backend::sysfs::{Kernel, Roots};
    let t = tempfile::tempdir().unwrap();
    let put = |rel: &str, content: &str| {
        let p = t.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    };
    put("sys/block/sda/size", "1000\n");
    put("sys/block/sda/removable", "1\n");
    put("sys/block/sda/device/model", "Stick\n");
    put("sys/block/sda/sda1/partition", "1\n");
    put("sys/block/sda/sda1/size", "900\n");
    put("proc/self/mountinfo", "");
    let roots = Roots { sys: t.path().join("sys"), proc: t.path().join("proc"), udev: t.path().join("udev") };
    let k = Kernel::at(roots).unwrap();
    let (core, s) = (Core::default(), Storage::new(Ok(k), Config::default()));
    s.refresh(&core).await.unwrap();
    let d = ask(&core, &s, DEVICES, "").await;
    assert_eq!(d["backend"], "kernel");
    assert_eq!(d["devices"].as_array().unwrap().len(), 2);
    assert!(s.health().1.starts_with("kernel, read-only (no UDisks2)"), "{}", s.health().1);
    assert_eq!(ask(&core, &s, PERMISSIONS, "").await["backend"], "kernel");

    handle(&core, &question(PLAN, r#"{"action":"format","device":"/dev/sda1","fstype":"ext4"}"#), &s).await.unwrap();
    let said = core.take();
    assert!(said[0].starts_with("fail unsupported: the kernel backend only reads"), "{said:?}");
    let ack = tell(&core, &s, MOUNT, json!({ "device": "/dev/sda1" })).await;
    assert!(ack.contains("unsupported"), "{ack}");
}

/// The Plugin with a history kept an hour, read every second.
fn kept(fake: &Arc<Fake>) -> Arc<Storage> {
    let config = Config { history_seconds: 3600, history_step: Duration::from_millis(1000), ..Default::default() };
    Storage::new(Ok(fake.clone()), config)
}

#[tokio::test]
async fn the_history_is_off_unless_the_application_keeps_one() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = storage(&fake);
    s.read_history().unwrap();
    handle(&core, &question(HISTORY, ""), &s).await.unwrap();
    assert_eq!(core.take(), ["fail unsupported: the application keeps no history: --history-seconds is 0"]);
    assert_eq!(ask(&core, &s, IO, "").await["sequence"], 1, "nothing was read for it");
}

#[test]
fn the_arguments_of_the_history() {
    let args = |a: &[&str]| Config::from_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let (c, unread) = args(&[]);
    assert_eq!((c.history_seconds, c.history_step, unread.len()), (0, Duration::from_millis(10_000), 0));
    let (c, unread) = args(&["--history-seconds", "21600", "--history-step-ms", "5000"]);
    assert_eq!((c.history_seconds, c.history_step, unread.len()), (21600, Duration::from_millis(5000), 0));
    let (c, unread) = args(&["--history-step-ms", "10"]);
    assert_eq!((c.history_step, unread), (Duration::from_millis(10_000), vec!["--history-step-ms takes a number from 1000 to 3600000".to_string()]));
}

#[tokio::test]
async fn each_disk_whole_keeps_its_history_joined_to_the_stream_by_its_sequence() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = kept(&fake);
    let empty = ask(&core, &s, HISTORY, "{}").await;
    assert_eq!((empty["sequence"].clone(), empty["since_ms"].clone(), empty["series"].clone()), (json!(0), Value::Null, json!([])));

    // A disk, a partition of it, a volume and a loop device: only the disk keeps a history.
    for step in 1..=3u64 {
        *fake.stats.lock().unwrap() =
            vec![stat("nvme0n1", step * 4096, step * 100), stat("nvme0n1p1", step * 4096, step * 100), stat("dm-0", step * 4096, 0), stat("loop0", 8, 0)];
        s.read_history().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let a = ask(&core, &s, HISTORY, r#"{"stream":"storage.io"}"#).await;
    assert_eq!((a["schema"].clone(), a["stream"].clone(), a["sequence"].clone(), a["step_ms"].clone()), (json!(1), json!(IO), json!(3), json!(1000)));
    let names: Vec<&str> = a["series"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["nvme0n1.read_bps", "nvme0n1.write_bps", "nvme0n1.busy_percent"]);
    assert_eq!((a["series"][0]["unit"].clone(), a["series"][2]["unit"].clone()), (json!("B/s"), json!("%")));
    let read = a["series"][0]["points"].as_array().unwrap();
    assert_eq!(read.len(), 2, "the first reading measures nothing yet: {a}");
    assert!(read.iter().all(|p| p["value"].as_f64().unwrap() > 10_000.0), "{a}");

    // A late interface: subscribed, the stream's reading counts in the same sequence as the history's.
    s.activated(&core, IO).await.unwrap();
    assert_eq!(json_of(&core.take()[0], 2)["sequence"], 4);
    s.read_history().unwrap();
    assert_eq!(ask(&core, &s, HISTORY, "{}").await["sequence"], 5);
    s.read_io(&core).await.unwrap();
    assert_eq!(json_of(&core.take()[0], 2)["sequence"], 6, "dropped at or below 5, kept above");

    // One series asked for, and what is refused.
    let busy = ask(&core, &s, HISTORY, r#"{"series":["nvme0n1.busy_percent"],"points":10}"#).await;
    assert_eq!(busy["series"].as_array().unwrap().len(), 1);
    for (payload, said) in [
        (r#"{"stream":"storage.usage"}"#, "fail not_found: storage.usage keeps no history"),
        (r#"{"series":["nvme0n1p1.read_bps"]}"#, "fail not_found: storage.io keeps no series nvme0n1p1.read_bps"),
        (r#"{"points":1}"#, "fail invalid: points is 1"),
        (r#"{"seconds":0}"#, "fail invalid: seconds is 0"),
        (r#"{"disk":"nvme0n1"}"#, "fail invalid: the payload is not what storage.history takes"),
    ] {
        handle(&core, &question(HISTORY, payload), &s).await.unwrap();
        let got = core.take();
        assert!(got[0].starts_with(said), "{payload}: {got:?}");
    }
}

#[tokio::test]
async fn a_disk_that_comes_starts_its_history_and_one_that_goes_takes_it_away() {
    let (fake, core) = (Fake::new(), Core::default());
    let s = kept(&fake);
    for step in 1..=3u64 {
        *fake.stats.lock().unwrap() = vec![stat("nvme0n1", step * 4096, step * 10)];
        s.read_history().unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let since = ask(&core, &s, HISTORY, "{}").await["since_ms"].as_u64().unwrap();

    // A stick plugged in: its history starts at its first reading; the disk's goes on.
    for step in 4..=5u64 {
        *fake.stats.lock().unwrap() = vec![stat("nvme0n1", step * 4096, step * 10), stat("sda", step * 512, step)];
        s.read_history().unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let both = ask(&core, &s, HISTORY, "{}").await;
    assert_eq!(both["series"].as_array().unwrap().len(), 6);
    assert_eq!(both["since_ms"], since, "the oldest moment any disk keeps");
    let sda = ask(&core, &s, HISTORY, r#"{"series":["sda.read_bps"]}"#).await;
    assert_eq!(sda["series"][0]["points"].as_array().unwrap().len(), 1, "measured from its first reading: {sda}");

    // The stick pulled out: its series go with it.
    *fake.stats.lock().unwrap() = vec![stat("nvme0n1", 6 * 4096, 60)];
    s.read_history().unwrap();
    let after = ask(&core, &s, HISTORY, "{}").await;
    let names: Vec<&str> = after["series"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["nvme0n1.read_bps", "nvme0n1.write_bps", "nvme0n1.busy_percent"]);
    handle(&core, &question(HISTORY, r#"{"series":["sda.read_bps"]}"#), &s).await.unwrap();
    assert!(core.take()[0].starts_with("fail not_found: "));
}

#[tokio::test]
async fn many_disks_over_six_hours_stay_within_one_answer() {
    let (fake, core) = (Fake::new(), Core::default());
    let config = Config { history_seconds: 6 * 3600, history_step: Duration::from_millis(1000), ..Default::default() };
    let s = Storage::new(Ok(fake.clone()), config);
    let disks = ["nvme0n1", "sda", "sdb"];
    // Read as fast as the case runs: the instants are close, and the history holds every reading.
    for step in 1..=4000u64 {
        *fake.stats.lock().unwrap() = disks.iter().map(|d| stat(d, step * 4096, step)).collect();
        s.read_history().unwrap();
    }
    let a = ask(&core, &s, HISTORY, "{}").await;
    let total: usize = a["series"].as_array().unwrap().iter().map(|s| s["points"].as_array().unwrap().len()).sum();
    assert!(total <= 10_000, "{total} points");
    assert_eq!(a["series"].as_array().unwrap().len(), 9);
}

