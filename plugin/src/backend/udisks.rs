//! UDisks2 on the system bus.
//!
//! [`Udisks`] reads the drives and the block devices from UDisks2's object manager, asks polkit what the
//! account may do, carries out the changes UDisks2 offers, and says when any of its objects changed. Every
//! call it makes says `auth.no_user_interaction`: a unit has no one to ask for a password, so what polkit
//! does not allow outright is refused at once rather than left waiting.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::broadcast;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::Connection;

use super::{
    kernel, BlockDevice, DiskStat, Drive, FormatRequest, Health, Kind, MountEntry, PartitionRequest, Permission,
    Secret, Snapshot, Space, StorageBackend, StorageError,
};

pub const BUS: &str = "org.freedesktop.UDisks2";
const ROOT: &str = "/org/freedesktop/UDisks2";
const I_BLOCK: &str = "org.freedesktop.UDisks2.Block";
const I_DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const I_ATA: &str = "org.freedesktop.UDisks2.Drive.Ata";
const I_NVME: &str = "org.freedesktop.UDisks2.NVMe.Controller";
const I_PART: &str = "org.freedesktop.UDisks2.Partition";
const I_TABLE: &str = "org.freedesktop.UDisks2.PartitionTable";
const I_FS: &str = "org.freedesktop.UDisks2.Filesystem";
const I_LOOP: &str = "org.freedesktop.UDisks2.Loop";
const I_CRYPT: &str = "org.freedesktop.UDisks2.Encrypted";

/// The polkit actions of UDisks2 that `storage.permissions` asks about.
pub const ACTIONS: [&str; 13] = [
    "org.freedesktop.udisks2.filesystem-mount",
    "org.freedesktop.udisks2.filesystem-mount-system",
    "org.freedesktop.udisks2.filesystem-unmount-others",
    "org.freedesktop.udisks2.encrypted-unlock",
    "org.freedesktop.udisks2.encrypted-unlock-system",
    "org.freedesktop.udisks2.encrypted-lock-others",
    "org.freedesktop.udisks2.eject-media",
    "org.freedesktop.udisks2.eject-media-system",
    "org.freedesktop.udisks2.power-off-drive",
    "org.freedesktop.udisks2.power-off-drive-system",
    "org.freedesktop.udisks2.modify-device",
    "org.freedesktop.udisks2.modify-device-system",
    "org.freedesktop.udisks2.ata-smart-update",
];

pub type Props = HashMap<String, OwnedValue>;
pub type Objects = HashMap<OwnedObjectPath, HashMap<String, Props>>;
/// One object's interfaces and their properties.
type Interfaces = HashMap<String, Props>;

fn raw(v: &OwnedValue) -> &Value<'static> {
    let mut r: &Value<'static> = v;
    while let Value::Value(b) = r {
        r = b;
    }
    r
}

fn p_str(p: &Props, k: &str) -> Option<String> {
    match raw(p.get(k)?) {
        Value::Str(s) => Some(s.to_string()).filter(|s| !s.is_empty()),
        _ => None,
    }
}

fn p_u64(p: &Props, k: &str) -> Option<u64> {
    match raw(p.get(k)?) {
        Value::U64(n) => Some(*n),
        Value::U32(n) => Some(u64::from(*n)),
        Value::U16(n) => Some(u64::from(*n)),
        Value::I64(n) => u64::try_from(*n).ok(),
        Value::I32(n) => u64::try_from(*n).ok(),
        _ => None,
    }
}

fn p_i64(p: &Props, k: &str) -> Option<i64> {
    match raw(p.get(k)?) {
        Value::I64(n) => Some(*n),
        Value::I32(n) => Some(i64::from(*n)),
        Value::U64(n) => i64::try_from(*n).ok(),
        Value::U32(n) => Some(i64::from(*n)),
        _ => None,
    }
}

fn p_f64(p: &Props, k: &str) -> Option<f64> {
    match raw(p.get(k)?) {
        Value::F64(n) => Some(*n),
        Value::U16(n) => Some(f64::from(*n)),
        _ => None,
    }
}

fn p_bool(p: &Props, k: &str) -> Option<bool> {
    match raw(p.get(k)?) {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn p_obj(p: &Props, k: &str) -> Option<String> {
    match raw(p.get(k)?) {
        Value::ObjectPath(o) => Some(o.to_string()).filter(|s| s != "/"),
        _ => None,
    }
}

fn bytes_of(v: &Value<'_>) -> Option<Vec<u8>> {
    match v {
        Value::Array(a) => a.iter().map(|x| if let Value::U8(b) = x { Some(*b) } else { None }).collect(),
        _ => None,
    }
}

fn nul_str(b: Vec<u8>) -> String {
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

fn p_bytestr(p: &Props, k: &str) -> Option<String> {
    bytes_of(raw(p.get(k)?)).map(nul_str).filter(|s| !s.is_empty())
}

fn p_mounts(p: &Props, k: &str) -> Option<Vec<String>> {
    match raw(p.get(k)?) {
        Value::Array(a) => Some(a.iter().filter_map(bytes_of).map(nul_str).filter(|s| !s.is_empty()).collect()),
        _ => None,
    }
}

fn p_strs(p: &Props, k: &str) -> Vec<String> {
    match p.get(k).map(raw) {
        Some(Value::Array(a)) => a.iter().filter_map(|x| if let Value::Str(s) = x { Some(s.to_string()) } else { None }).collect(),
        _ => vec![],
    }
}

/// UDisks2 writes a block device's object name with every byte outside `[A-Za-z0-9]` as `_xx`.
pub fn unescape_name(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'_' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `/org/freedesktop/UDisks2/block_devices/dm_2d0` is `/dev/dm-0`.
pub fn device_of_object(path: &str) -> Option<String> {
    path.strip_prefix(ROOT)?.strip_prefix("/block_devices/").map(|n| format!("/dev/{}", unescape_name(n)))
}

/// The drive's own self-assessment, from its ATA or NVMe interface: failing, or not, or not known.
fn failing(ifs: &HashMap<String, Props>) -> Option<bool> {
    if let Some(a) = ifs.get(I_ATA) {
        if p_u64(a, "SmartUpdated").unwrap_or(0) == 0 {
            return None;
        }
        return p_bool(a, "SmartFailing");
    }
    if let Some(n) = ifs.get(I_NVME) {
        if p_u64(n, "SmartUpdated").unwrap_or(0) == 0 {
            return None;
        }
        return Some(!p_strs(n, "SmartCriticalWarning").is_empty());
    }
    None
}

/// The model, from what UDisks2's object manager holds. A device-mapper device's kind is the kernel's to
/// say: `dm_uuid` reads it.
pub fn parse_objects(objs: &Objects, dm_uuid: impl Fn(&str) -> Option<String>) -> Snapshot {
    let mut by_object: HashMap<String, String> = HashMap::new();
    for (op, ifs) in objs {
        if let Some(dev) = ifs.get(I_BLOCK).and_then(|b| p_bytestr(b, "Device")) {
            by_object.insert(op.to_string(), dev);
        }
    }
    let mut snap = Snapshot::default();
    for (op, ifs) in objs {
        let Some(d) = ifs.get(I_DRIVE) else { continue };
        let id = op.as_str().rsplit('/').next().unwrap_or("").to_string();
        let rotation = p_i64(d, "RotationRate");
        let nvme = ifs.contains_key(I_NVME);
        snap.drives.push(Drive {
            id,
            vendor: p_str(d, "Vendor").unwrap_or_default(),
            model: p_str(d, "Model").unwrap_or_default(),
            serial: p_str(d, "Serial"),
            size: p_u64(d, "Size").unwrap_or(0),
            rotational: match rotation {
                Some(0) => Some(false),
                Some(r) if r > 0 => Some(true),
                _ => None,
            },
            removable: p_bool(d, "Removable").unwrap_or(false),
            media_available: p_bool(d, "MediaAvailable").unwrap_or(false),
            media: p_str(d, "Media"),
            bus: p_str(d, "ConnectionBus").or_else(|| nvme.then(|| "nvme".to_string())),
            ejectable: p_bool(d, "Ejectable").unwrap_or(false),
            can_power_off: p_bool(d, "CanPowerOff").unwrap_or(false),
            device: None,
            failing: failing(ifs),
        });
    }
    snap.drives.sort_by(|a, b| a.id.cmp(&b.id));

    for ifs in objs.values() {
        let Some(b) = ifs.get(I_BLOCK) else { continue };
        let Some(path) = p_bytestr(b, "Device") else { continue };
        let name = path.rsplit('/').next().unwrap_or("").to_string();
        let size = p_u64(b, "Size").unwrap_or(0);
        // A loop device with nothing attached, a RAM disk: nothing a person keeps anything on.
        if name.starts_with("ram") || name.starts_with("zram") || (size == 0 && name.starts_with("loop")) {
            continue;
        }
        let drive = p_obj(b, "Drive").map(|o| o.rsplit('/').next().unwrap_or("").to_string());
        let removable = drive.as_ref().and_then(|id| snap.drive(id)).map(|d| d.removable).unwrap_or(false);
        let backing = p_obj(b, "CryptoBackingDevice");
        let kind = if ifs.contains_key(I_PART) {
            Kind::Partition
        } else if ifs.contains_key(I_LOOP) {
            Kind::Loop
        } else if name.starts_with("dm-") {
            match kernel::kind_of(&name, dm_uuid(&name).as_deref()) {
                Kind::Other if backing.is_some() => Kind::Crypt,
                k => k,
            }
        } else {
            kernel::kind_of(&name, None)
        };
        let mut dev = BlockDevice::new(&path, kind);
        dev.size = size;
        dev.usage = p_str(b, "IdUsage");
        dev.fstype = p_str(b, "IdType");
        dev.label = p_str(b, "IdLabel");
        dev.uuid = p_str(b, "IdUUID");
        dev.read_only = p_bool(b, "ReadOnly").unwrap_or(false);
        dev.hint_system = p_bool(b, "HintSystem").unwrap_or(true);
        dev.drive = drive;
        dev.removable = removable;
        if let Some(t) = ifs.get(I_TABLE) {
            dev.partition_table = p_str(t, "Type");
        }
        if let Some(p) = ifs.get(I_PART) {
            dev.partition_type = p_str(p, "Type");
            dev.parent = p_obj(p, "Table").and_then(|t| by_object.get(&t).cloned());
        }
        if let Some(c) = &backing {
            dev.parent = by_object.get(c).cloned();
        }
        if let Some(e) = ifs.get(I_CRYPT) {
            dev.cleartext = p_obj(e, "CleartextDevice").and_then(|c| by_object.get(&c).cloned());
        }
        if let Some(l) = ifs.get(I_LOOP) {
            dev.backing_file = p_bytestr(l, "BackingFile");
        }
        if let Some(f) = ifs.get(I_FS) {
            dev.mountpoints = p_mounts(f, "MountPoints").unwrap_or_default();
        }
        snap.devices.push(dev);
    }
    for d in snap.drives.iter_mut() {
        d.device = snap
            .devices
            .iter()
            .find(|b| b.drive.as_deref() == Some(d.id.as_str()) && b.kind != Kind::Partition && b.parent.is_none())
            .map(|b| b.path.clone());
    }
    snap.devices.sort_by(|a, b| natural(&a.path).cmp(&natural(&b.path)));
    snap
}

/// `sda` before `sda1` before `sda2` before `sda10`.
fn natural(s: &str) -> Vec<(String, u64)> {
    let mut out = vec![];
    let mut text = String::new();
    let mut digits = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            if !digits.is_empty() {
                out.push((std::mem::take(&mut text), digits.parse().unwrap_or(0)));
                digits.clear();
            }
            text.push(c);
        }
    }
    out.push((text, digits.parse().unwrap_or(0)));
    out
}

fn kelvin(k: f64) -> Option<f64> {
    (k > 0.0).then_some(k - 273.15)
}

pub fn health_from(drive: &str, ifs: &HashMap<String, Props>) -> Health {
    if let Some(p) = ifs.get(I_ATA) {
        if p_bool(p, "SmartSupported") == Some(false) {
            return Health::unavailable(drive, "the drive has no self-assessment");
        }
        if p_u64(p, "SmartUpdated").unwrap_or(0) == 0 {
            return Health::unavailable(drive, "UDisks2 has not read the drive's self-assessment yet");
        }
        return Health {
            drive: drive.into(),
            available: true,
            reason: String::new(),
            source: "ata".into(),
            passed: p_bool(p, "SmartFailing").map(|f| !f),
            temperature_c: p_f64(p, "SmartTemperature").and_then(kelvin),
            power_on_hours: p_u64(p, "SmartPowerOnSeconds").map(|s| s / 3600),
            bad_sectors: p_i64(p, "SmartNumBadSectors"),
            ..Default::default()
        };
    }
    if let Some(p) = ifs.get(I_NVME) {
        if p_u64(p, "SmartUpdated").unwrap_or(0) == 0 {
            return Health::unavailable(drive, "UDisks2 has not read the drive's self-assessment yet");
        }
        return Health {
            drive: drive.into(),
            available: true,
            reason: String::new(),
            source: "nvme".into(),
            passed: Some(p_strs(p, "SmartCriticalWarning").is_empty()),
            temperature_c: p_f64(p, "SmartTemperature").and_then(kelvin),
            power_on_hours: p_u64(p, "SmartPowerOnHours"),
            bad_sectors: None,
            ..Default::default()
        };
    }
    Health::unavailable(drive, "UDisks2 reads no self-assessment from this drive: a USB bridge, a card, a virtual disk")
}

fn map_err(e: zbus::Error) -> StorageError {
    if let zbus::Error::MethodError(name, desc, _) = &e {
        let n = name.as_str();
        let d = desc.clone().unwrap_or_else(|| n.to_string());
        return if n.contains("NotAuthorized") || n.contains("AccessDenied") {
            StorageError::PermissionDenied(d)
        } else if n.contains("NotSupported") {
            StorageError::Unsupported(d)
        } else if n.contains("DeviceBusy") || n.contains("AlreadyMounted") || n.contains("NotMounted") {
            StorageError::Busy(d)
        } else if n.contains("UnknownObject") || n.contains("UnknownMethod") || n.contains("UnknownInterface") {
            StorageError::NotFound(d)
        } else if n.contains("ServiceUnknown") || n.contains("NameHasNoOwner") {
            StorageError::Unavailable(d)
        } else {
            StorageError::Bus(d)
        };
    }
    StorageError::Bus(e.to_string())
}

/// What every call to UDisks2 says, apart from its own options: no one is there to authenticate.
fn options() -> HashMap<&'static str, Value<'static>> {
    HashMap::from([("auth.no_user_interaction", Value::from(true))])
}

pub struct Udisks {
    conn: Connection,
    changed: broadcast::Sender<()>,
}

impl Udisks {
    /// Finds UDisks2 on the system bus, starting it where the bus can, and starts listening for its
    /// changes.
    pub async fn connect() -> Result<Arc<Udisks>, StorageError> {
        let conn = Connection::system().await.map_err(|e| StorageError::Unavailable(format!("the system bus: {e}")))?;
        let (changed, _) = broadcast::channel(64);
        let me = Arc::new(Udisks { conn, changed });
        me.objects().await.map_err(|e| StorageError::Unavailable(format!("UDisks2 does not answer: {e}")))?;
        let (conn, tx) = (me.conn.clone(), me.changed.clone());
        tokio::spawn(async move {
            let _ = listen(conn, tx).await;
        });
        Ok(me)
    }

    async fn objects(&self) -> Result<Objects, StorageError> {
        let proxy = zbus::Proxy::new(&self.conn, BUS, ROOT, "org.freedesktop.DBus.ObjectManager").await.map_err(map_err)?;
        proxy.call("GetManagedObjects", &()).await.map_err(map_err)
    }

    /// The object of a block device, by its node or one of its links (`/dev/disk/by-label/…`).
    async fn block(&self, device: &str) -> Result<(OwnedObjectPath, HashMap<String, Props>), StorageError> {
        let real = std::fs::canonicalize(device).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let objs = self.objects().await?;
        objs.into_iter()
            .find(|(_, ifs)| {
                ifs.get(I_BLOCK).and_then(|b| p_bytestr(b, "Device")).is_some_and(|d| d == device || d == real)
            })
            .ok_or_else(|| StorageError::NotFound(format!("UDisks2 knows no block device {device}")))
    }

    async fn drive_of(&self, device: &str) -> Result<String, StorageError> {
        let (_, ifs) = self.block(device).await?;
        ifs.get(I_BLOCK)
            .and_then(|b| p_obj(b, "Drive"))
            .ok_or_else(|| StorageError::Unsupported(format!("{device} is on no drive UDisks2 knows")))
    }

    async fn proxy(&self, path: &str, iface: &'static str) -> Result<zbus::Proxy<'static>, StorageError> {
        zbus::Proxy::new(&self.conn, BUS, path.to_string(), iface).await.map_err(map_err)
    }
}

/// Every signal UDisks2 sends about a drive or a block device is one "something changed"; its jobs, which
/// say their progress many times a second, are not.
async fn listen(conn: Connection, tx: broadcast::Sender<()>) -> zbus::Result<()> {
    let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).sender(BUS)?.path_namespace(ROOT)?.build();
    let mut stream = zbus::MessageStream::for_match_rule(rule, &conn, None).await?;
    let jobs = format!("{ROOT}/jobs");
    while let Some(Ok(msg)) = stream.next().await {
        let header = msg.header();
        let path = header.path().map(|p| p.to_string()).unwrap_or_default();
        if path.starts_with(&jobs) {
            continue;
        }
        // The object manager's own signals name the object they are about first.
        let about = match header.member().map(|m| m.as_str()) {
            Some("InterfacesAdded") => msg.body().deserialize::<(OwnedObjectPath, Interfaces)>().ok().map(|(p, _)| p),
            Some("InterfacesRemoved") => msg.body().deserialize::<(OwnedObjectPath, Vec<String>)>().ok().map(|(p, _)| p),
            _ => None,
        };
        if about.is_some_and(|p| p.as_str().starts_with(&jobs)) {
            continue;
        }
        let _ = tx.send(());
    }
    Ok(())
}

/// Asks polkit, without prompting, whether this connection may do an action: `yes`, `auth` or `no`.
async fn polkit(conn: &Connection, action: &str) -> zbus::Result<&'static str> {
    let name = conn.unique_name().map(|n| n.to_string()).ok_or_else(|| zbus::Error::Failure("no unique name".into()))?;
    let subject: (&str, HashMap<&str, Value<'_>>) = ("system-bus-name", HashMap::from([("name", Value::from(name))]));
    let details: HashMap<&str, &str> = HashMap::new();
    let proxy = zbus::Proxy::new(
        conn,
        "org.freedesktop.PolicyKit1",
        "/org/freedesktop/PolicyKit1/Authority",
        "org.freedesktop.PolicyKit1.Authority",
    )
    .await?;
    let (authorized, challenge, _): (bool, bool, HashMap<String, String>) =
        proxy.call("CheckAuthorization", &(subject, action, details, 0u32, "")).await?;
    Ok(if authorized {
        "yes"
    } else if challenge {
        "auth"
    } else {
        "no"
    })
}

#[async_trait]
impl StorageBackend for Udisks {
    async fn snapshot(&self) -> Result<Snapshot, StorageError> {
        let objs = self.objects().await?;
        Ok(parse_objects(&objs, kernel::dm_uuid))
    }

    async fn health(&self, drive: &str) -> Result<Health, StorageError> {
        let objs = self.objects().await?;
        let path = format!("{ROOT}/drives/{drive}");
        let Some((_, ifs)) = objs.iter().find(|(p, _)| p.as_str() == path) else {
            return Err(StorageError::NotFound(format!("no drive {drive}")));
        };
        let mut h = health_from(drive, ifs);
        if h.temperature_c.is_none() {
            // The disk's node names the sensor the kernel has for it, where it has one.
            let node = objs
                .values()
                .filter_map(|ifs| ifs.get(I_BLOCK))
                .filter(|b| p_obj(b, "Drive").as_deref() == Some(path.as_str()))
                .filter_map(|b| p_bytestr(b, "Device"))
                .min_by_key(|d| d.len());
            if let Some(t) = node.and_then(|n| kernel::hwmon_temperature(n.trim_start_matches("/dev/"))) {
                h.temperature_c = Some(t);
                if !h.available {
                    h.available = true;
                    h.source = "hwmon".into();
                    h.reason = format!("{}; the temperature is the kernel's sensor", h.reason);
                }
            }
        }
        Ok(h)
    }

    async fn permissions(&self) -> Result<Vec<Permission>, StorageError> {
        let mut out = Vec::with_capacity(ACTIONS.len());
        for action in ACTIONS {
            let result = polkit(&self.conn, action).await.map_err(|e| StorageError::Unavailable(format!("polkit: {e}")))?;
            out.push(Permission { action: action.to_string(), result: result.to_string() });
        }
        Ok(out)
    }

    fn mounts(&self) -> Result<Vec<MountEntry>, StorageError> {
        kernel::read_mounts().ok_or_else(|| StorageError::Unavailable("/proc/self/mountinfo cannot be read".into()))
    }

    fn swaps(&self) -> Vec<String> {
        kernel::read_swaps()
    }

    fn diskstats(&self) -> Result<Vec<DiskStat>, StorageError> {
        kernel::read_diskstats().ok_or_else(|| StorageError::Unavailable("/proc/diskstats cannot be read".into()))
    }

    fn space(&self, mountpoint: &str) -> Option<Space> {
        kernel::space_of(mountpoint)
    }

    async fn mount(&self, device: &str, options_given: Option<&str>) -> Result<String, StorageError> {
        let (path, _) = self.block(device).await?;
        let mut o = options();
        if let Some(given) = options_given {
            o.insert("options", Value::from(given.to_string()));
        }
        self.proxy(path.as_str(), I_FS).await?.call("Mount", &(o,)).await.map_err(map_err)
    }

    async fn unmount(&self, device: &str) -> Result<(), StorageError> {
        let (path, _) = self.block(device).await?;
        self.proxy(path.as_str(), I_FS).await?.call("Unmount", &(options(),)).await.map_err(map_err)
    }

    async fn unlock(&self, device: &str, passphrase: &Secret) -> Result<String, StorageError> {
        let (path, _) = self.block(device).await?;
        let clear: OwnedObjectPath = self
            .proxy(path.as_str(), I_CRYPT)
            .await?
            .call("Unlock", &(passphrase.expose(), options()))
            .await
            .map_err(map_err)?;
        Ok(device_of_object(clear.as_str()).unwrap_or_else(|| clear.to_string()))
    }

    async fn lock(&self, device: &str) -> Result<(), StorageError> {
        let (path, _) = self.block(device).await?;
        self.proxy(path.as_str(), I_CRYPT).await?.call("Lock", &(options(),)).await.map_err(map_err)
    }

    async fn eject(&self, device: &str) -> Result<(), StorageError> {
        let drive = self.drive_of(device).await?;
        self.proxy(&drive, I_DRIVE).await?.call("Eject", &(options(),)).await.map_err(map_err)
    }

    async fn power_off(&self, device: &str) -> Result<(), StorageError> {
        let drive = self.drive_of(device).await?;
        self.proxy(&drive, I_DRIVE).await?.call("PowerOff", &(options(),)).await.map_err(map_err)
    }

    async fn format(&self, r: &FormatRequest) -> Result<(), StorageError> {
        let (path, _) = self.block(&r.device).await?;
        let mut o = options();
        if let Some(label) = r.label.as_deref().filter(|l| !l.is_empty()) {
            o.insert("label", Value::from(label.to_string()));
        }
        o.insert("update-partition-type", Value::from(true));
        self.proxy(path.as_str(), I_BLOCK).await?.call("Format", &(r.fstype.as_str(), o)).await.map_err(map_err)
    }

    async fn create_partition(&self, r: &PartitionRequest) -> Result<String, StorageError> {
        let (path, _) = self.block(&r.device).await?;
        let made: OwnedObjectPath = self
            .proxy(path.as_str(), I_TABLE)
            .await?
            .call("CreatePartition", &(r.offset, r.size, r.r#type.as_str(), r.name.as_str(), options()))
            .await
            .map_err(map_err)?;
        Ok(device_of_object(made.as_str()).unwrap_or_else(|| made.to_string()))
    }

    fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changed.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ov<'a, T: Into<Value<'a>>>(v: T) -> OwnedValue {
        OwnedValue::try_from(v.into()).unwrap()
    }
    fn bytes(s: &str) -> OwnedValue {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        ov(zbus::zvariant::Array::from(b))
    }
    fn props(v: Vec<(&str, OwnedValue)>) -> Props {
        v.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }
    fn op(s: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(s).unwrap()
    }

    /// A stick with a GPT, one LUKS partition unlocked onto dm-0, which carries ext4 mounted.
    fn sample() -> Objects {
        let drive = "/org/freedesktop/UDisks2/drives/ACME_Stick_123";
        let mut o = Objects::new();
        o.insert(
            op(drive),
            HashMap::from([
                (I_DRIVE.to_string(), props(vec![
                    ("Vendor", ov("ACME")), ("Model", ov("Stick")), ("Serial", ov("123")), ("Size", ov(1000u64)),
                    ("Removable", ov(true)), ("RotationRate", ov(0i32)), ("CanPowerOff", ov(true)),
                    ("Ejectable", ov(true)), ("MediaAvailable", ov(true)), ("ConnectionBus", ov("usb")),
                ])),
                (I_ATA.to_string(), props(vec![("SmartUpdated", ov(5u64)), ("SmartFailing", ov(true)), ("SmartSupported", ov(true))])),
            ]),
        );
        o.insert(
            op("/org/freedesktop/UDisks2/block_devices/sdb"),
            HashMap::from([
                (I_BLOCK.to_string(), props(vec![("Device", bytes("/dev/sdb")), ("Size", ov(1000u64)), ("Drive", ov(op(drive))), ("HintSystem", ov(false))])),
                (I_TABLE.to_string(), props(vec![("Type", ov("gpt"))])),
            ]),
        );
        o.insert(
            op("/org/freedesktop/UDisks2/block_devices/sdb1"),
            HashMap::from([
                (I_BLOCK.to_string(), props(vec![
                    ("Device", bytes("/dev/sdb1")), ("Size", ov(900u64)), ("Drive", ov(op(drive))),
                    ("IdUsage", ov("crypto")), ("IdType", ov("crypto_LUKS")),
                ])),
                (I_PART.to_string(), props(vec![("Type", ov("0fc63daf")), ("Table", ov(op("/org/freedesktop/UDisks2/block_devices/sdb")))])),
                (I_CRYPT.to_string(), props(vec![("CleartextDevice", ov(op("/org/freedesktop/UDisks2/block_devices/dm_2d0")))])),
            ]),
        );
        o.insert(
            op("/org/freedesktop/UDisks2/block_devices/dm_2d0"),
            HashMap::from([
                (I_BLOCK.to_string(), props(vec![
                    ("Device", bytes("/dev/dm-0")), ("Size", ov(880u64)),
                    ("CryptoBackingDevice", ov(op("/org/freedesktop/UDisks2/block_devices/sdb1"))),
                    ("IdUsage", ov("filesystem")), ("IdType", ov("ext4")), ("IdLabel", ov("data")),
                ])),
                (I_FS.to_string(), props(vec![("MountPoints", ov(vec![b"/run/media/u/data\0".to_vec()]))])),
            ]),
        );
        o.insert(
            op("/org/freedesktop/UDisks2/block_devices/loop0"),
            HashMap::from([
                (I_BLOCK.to_string(), props(vec![("Device", bytes("/dev/loop0")), ("Size", ov(0u64))])),
                (I_LOOP.to_string(), props(vec![])),
            ]),
        );
        o
    }

    #[test]
    fn the_objects_make_the_model() {
        let s = parse_objects(&sample(), |_| Some("CRYPT-LUKS2-x".into()));
        assert_eq!(s.drives.len(), 1);
        let d = &s.drives[0];
        assert_eq!((d.id.as_str(), d.removable, d.rotational, d.failing), ("ACME_Stick_123", true, Some(false), Some(true)));
        assert_eq!(d.device.as_deref(), Some("/dev/sdb"));
        let paths: Vec<_> = s.devices.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, ["/dev/dm-0", "/dev/sdb", "/dev/sdb1"], "an empty loop device is left out");
        let part = s.device("/dev/sdb1").unwrap();
        assert_eq!((part.kind, part.parent.as_deref(), part.usage.as_deref()), (Kind::Partition, Some("/dev/sdb"), Some("crypto")));
        assert_eq!(part.cleartext.as_deref(), Some("/dev/dm-0"));
        assert!(part.removable);
        let clear = s.device("/dev/dm-0").unwrap();
        assert_eq!((clear.kind, clear.parent.as_deref()), (Kind::Crypt, Some("/dev/sdb1")));
        assert_eq!(clear.mountpoints, ["/run/media/u/data"]);
        assert_eq!(s.root_disk(clear).path, "/dev/sdb");
        assert_eq!(s.with_descendants("/dev/sdb").len(), 3);
    }

    #[test]
    fn names_and_health() {
        assert_eq!(unescape_name("dm_2d0"), "dm-0");
        assert_eq!(unescape_name("a_"), "a_");
        assert_eq!(device_of_object("/org/freedesktop/UDisks2/block_devices/nvme0n1p1").unwrap(), "/dev/nvme0n1p1");
        assert_eq!(device_of_object("/org/freedesktop/UDisks2/jobs/1"), None);
        let ok = HashMap::from([(I_ATA.to_string(), props(vec![
            ("SmartSupported", ov(true)), ("SmartUpdated", ov(1u64)), ("SmartFailing", ov(false)),
            ("SmartTemperature", ov(313.15f64)), ("SmartPowerOnSeconds", ov(7200u64)), ("SmartNumBadSectors", ov(0i64)),
        ]))]);
        let h = health_from("d", &ok);
        assert_eq!((h.available, h.passed, h.power_on_hours), (true, Some(true), Some(2)));
        assert!((h.temperature_c.unwrap() - 40.0).abs() < 0.01);
        let never = HashMap::from([(I_ATA.to_string(), props(vec![("SmartSupported", ov(true)), ("SmartUpdated", ov(0u64))]))]);
        assert!(!health_from("d", &never).available);
        assert!(!health_from("d", &HashMap::new()).available);
    }
}
