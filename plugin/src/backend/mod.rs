//! The host's storage, as UDisks2 and the kernel say it.
//!
//! [`StorageBackend`] is what the Plugin needs of the host: the drives and the block devices as they stand,
//! the kernel's mounts, swaps, counters and free space, a drive's health, what polkit allows, and the
//! changes UDisks2 carries out. [`udisks::Udisks`] is the real one; [`sysfs::Kernel`] reads what the kernel
//! holds where UDisks2 is not there, and does nothing; a test stands a fake in their place.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

pub mod kernel;
pub mod sysfs;
pub mod udisks;

#[derive(Debug)]
pub enum StorageError {
    /// UDisks2 is not on the system bus, or a file of the kernel cannot be read.
    Unavailable(String),
    /// No such device or drive.
    NotFound(String),
    /// polkit said no.
    PermissionDenied(String),
    /// The device or the drive cannot do it.
    Unsupported(String),
    /// The device is in use: mounted, open, or held by another job.
    Busy(String),
    /// UDisks2 refused what it was handed: a filesystem type, a passphrase, an offset.
    Invalid(String),
    Bus(String),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageError::Unavailable(m)
            | StorageError::NotFound(m)
            | StorageError::PermissionDenied(m)
            | StorageError::Unsupported(m)
            | StorageError::Busy(m)
            | StorageError::Invalid(m)
            | StorageError::Bus(m) => write!(f, "{m}"),
        }
    }
}

/// What a block device is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Disk,
    Partition,
    Loop,
    Lvm,
    Raid,
    Crypt,
    Rom,
    Other,
}

/// A drive: the physical thing, or the media in it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Drive {
    /// UDisks2's name for it, stable while it is plugged: `Samsung_SSD_970_EVO_S123`.
    pub id: String,
    pub vendor: String,
    pub model: String,
    pub serial: Option<String>,
    /// Bytes.
    pub size: u64,
    /// A spinning disk; `None` where UDisks2 does not know.
    pub rotational: Option<bool>,
    pub removable: bool,
    pub media_available: bool,
    /// `flash_sd`, `optical_cd`, …; `None` where UDisks2 does not know.
    pub media: Option<String>,
    /// `usb`, `sdio`, `ieee1394`, `nvme`; `None` where UDisks2 does not say.
    pub bus: Option<String>,
    pub ejectable: bool,
    pub can_power_off: bool,
    /// The whole disk's node, `/dev/sda`, where there is one.
    pub device: Option<String>,
    /// The drive's own self-assessment says it is failing; `None` where it has none, or none was read.
    pub failing: Option<bool>,
}

/// A block device: a disk, a partition, an unlocked volume, a loop device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockDevice {
    pub path: String,
    pub name: String,
    /// Bytes.
    pub size: u64,
    pub kind: Kind,
    /// What the content is: `filesystem`, `crypto`, `raid`, `other`; `None` where nothing was recognised.
    pub usage: Option<String>,
    pub fstype: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    /// `gpt` or `dos` on a disk that carries a partition table.
    pub partition_table: Option<String>,
    /// The partition's type: a GPT GUID or an MBR code.
    pub partition_type: Option<String>,
    /// The device this one sits on: the disk of a partition, the encrypted device of an unlocked one.
    pub parent: Option<String>,
    /// The [`Drive::id`] it belongs to.
    pub drive: Option<String>,
    pub mountpoints: Vec<String>,
    pub read_only: bool,
    pub removable: bool,
    /// UDisks2 counts it as the system's, not a user's.
    pub hint_system: bool,
    /// An encrypted device that is unlocked: the device its content is readable on.
    pub cleartext: Option<String>,
    /// A loop device's file.
    pub backing_file: Option<String>,
}

impl BlockDevice {
    pub fn new(path: &str, kind: Kind) -> Self {
        BlockDevice {
            path: path.to_string(),
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            size: 0,
            kind,
            usage: None,
            fstype: None,
            label: None,
            uuid: None,
            partition_table: None,
            partition_type: None,
            parent: None,
            drive: None,
            mountpoints: vec![],
            read_only: false,
            removable: false,
            hint_system: true,
            cleartext: None,
            backing_file: None,
        }
    }
}

/// The drives and the block devices, as they stand.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub drives: Vec<Drive>,
    pub devices: Vec<BlockDevice>,
}

impl Snapshot {
    pub fn device(&self, path: &str) -> Option<&BlockDevice> {
        self.devices.iter().find(|d| d.path == path)
    }

    pub fn drive(&self, id: &str) -> Option<&Drive> {
        self.drives.iter().find(|d| d.id == id)
    }

    pub fn drive_of(&self, dev: &BlockDevice) -> Option<&Drive> {
        self.drive(dev.drive.as_deref()?)
    }

    /// The device and everything stacked on it: its partitions, what is unlocked on them.
    pub fn with_descendants(&self, path: &str) -> Vec<&BlockDevice> {
        let mut out: Vec<&BlockDevice> = vec![];
        let mut frontier = vec![path.to_string()];
        while let Some(p) = frontier.pop() {
            if out.iter().any(|d| d.path == p) {
                continue;
            }
            let Some(d) = self.device(&p) else { continue };
            out.push(d);
            for c in self.devices.iter().filter(|c| c.parent.as_deref() == Some(p.as_str())) {
                frontier.push(c.path.clone());
            }
        }
        out
    }

    /// The whole disk a device is on, or the device itself.
    pub fn root_disk<'a>(&'a self, dev: &'a BlockDevice) -> &'a BlockDevice {
        let mut cur = dev;
        for _ in 0..16 {
            match cur.parent.as_deref().and_then(|p| self.device(p)) {
                Some(p) => cur = p,
                None => break,
            }
        }
        cur
    }
}

/// One line of the kernel's mount table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MountEntry {
    pub source: String,
    pub mountpoint: String,
    pub fstype: String,
    pub options: String,
    /// The root of the mount inside its filesystem: a btrfs subvolume, a bind mount.
    pub root: String,
    /// Mounted read-only.
    pub read_only: bool,
    /// Not backed by a block device: proc, tmpfs, cgroup, an overlay.
    pub pseudo: bool,
}

/// A filesystem's space, in bytes; `free` is what an unprivileged account may still write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Space {
    pub total: u64,
    pub used: u64,
    pub free: u64,
}

/// One line of the kernel's I/O counters, cumulative since boot.
#[derive(Debug, Clone, PartialEq)]
pub struct DiskStat {
    pub name: String,
    pub reads: u64,
    pub sectors_read: u64,
    pub writes: u64,
    pub sectors_written: u64,
    pub in_flight: u64,
    pub io_ms: u64,
    /// Whether it is a disk, whole: a device of its own under `/sys/block`, not a partition and not a
    /// volume made of others (`dm-*`, `md*`), whose I/O a disk already counts.
    pub disk: bool,
}

/// A drive's health, as its own self-assessment and its sensors say it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub drive: String,
    pub available: bool,
    /// Why it is not available, or what is missing.
    pub reason: String,
    /// `ata`, `nvme`, `hwmon`, or empty.
    pub source: String,
    /// The drive's own assessment passed.
    pub passed: Option<bool>,
    pub temperature_c: Option<f64>,
    pub power_on_hours: Option<u64>,
    pub bad_sectors: Option<i64>,
    /// The kernel's state of the device: `running`, `offline`, `blocked`. The kernel backend's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// An eMMC's two estimates of the life it used, in tenths, `11` past it. The kernel backend's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub life_time: Option<Vec<u8>>,
    /// An eMMC's reserved blocks: `normal`, `warning` or `urgent`. The kernel backend's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_eol: Option<String>,
    /// A software RAID array the drive is in that misses a member. The kernel backend's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raid: Option<String>,
}

impl Health {
    pub fn unavailable(drive: &str, reason: impl Into<String>) -> Self {
        Health {
            drive: drive.to_string(),
            available: false,
            reason: reason.into(),
            source: String::new(),
            passed: None,
            temperature_c: None,
            power_on_hours: None,
            bad_sectors: None,
            ..Default::default()
        }
    }
}

/// What polkit says this account may do: `yes`, `auth` (only after authenticating, which a unit cannot)
/// or `no`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Permission {
    pub action: String,
    pub result: String,
}

/// A secret, such as a passphrase: handed on, and never written. It prints as `<secret>`.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    /// The secret itself, for the one call that hands it on.
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<secret>")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormatRequest {
    pub device: String,
    pub fstype: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartitionRequest {
    /// A whole disk that carries a partition table.
    pub device: String,
    /// Bytes; 0 lets UDisks2 take the first free, aligned place.
    pub offset: u64,
    /// Bytes; 0 is as large as the free space allows.
    pub size: u64,
    /// The partition's type, a GPT GUID or an MBR code; empty is the table's default.
    pub r#type: String,
    pub name: String,
}

#[async_trait]
pub trait StorageBackend: Send + Sync + 'static {
    /// `udisks2`, or `kernel` where there is none.
    fn name(&self) -> &'static str {
        "udisks2"
    }
    /// It reads and does nothing: every command, and its plan, is unsupported.
    fn read_only(&self) -> bool {
        false
    }
    async fn snapshot(&self) -> Result<Snapshot, StorageError>;
    async fn health(&self, drive: &str) -> Result<Health, StorageError>;
    async fn permissions(&self) -> Result<Vec<Permission>, StorageError>;

    /// The kernel's mount table.
    fn mounts(&self) -> Result<Vec<MountEntry>, StorageError>;
    /// The devices in use as swap.
    fn swaps(&self) -> Vec<String>;
    fn diskstats(&self) -> Result<Vec<DiskStat>, StorageError>;
    fn space(&self, mountpoint: &str) -> Option<Space>;

    /// Returns where UDisks2 mounted it.
    async fn mount(&self, device: &str, options: Option<&str>) -> Result<String, StorageError>;
    async fn unmount(&self, device: &str) -> Result<(), StorageError>;
    /// Returns the device the content is readable on.
    async fn unlock(&self, device: &str, passphrase: &Secret) -> Result<String, StorageError>;
    async fn lock(&self, device: &str) -> Result<(), StorageError>;
    /// The drive the device is on.
    async fn eject(&self, device: &str) -> Result<(), StorageError>;
    async fn power_off(&self, device: &str) -> Result<(), StorageError>;
    async fn format(&self, request: &FormatRequest) -> Result<(), StorageError>;
    /// Returns the new partition's device.
    async fn create_partition(&self, request: &PartitionRequest) -> Result<String, StorageError>;

    /// Says that something changed, without saying what: the caller reads again.
    fn subscribe(&self) -> broadcast::Receiver<()>;
}
