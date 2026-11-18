//! What a change would do, and why it would be refused.
//!
//! [`plan`] is a pure function of the devices as they stand, the swaps, the application's [`Policy`] and
//! the change asked: it never touches the host. The Plugin makes the plan again from a fresh reading
//! before every change, and carries the change out only when nothing blocks it.
//!
//! Whatever the application says, the devices that hold the system are never changed: a mount of `/`,
//! `/boot`, `/usr`, `/var`, `/home` and the others below, the EFI system partition, a swap, and anything
//! they sit on or that sits on them.

use serde::Serialize;
use serde_json::json;

use crate::backend::{BlockDevice, FormatRequest, Kind, PartitionRequest, Snapshot};

/// Mount points whose device is the system's.
pub const SYSTEM_MOUNTS: &[&str] =
    &["/", "/boot", "/boot/efi", "/efi", "/usr", "/var", "/etc", "/home", "/root", "/opt", "/srv", "/nix", "/sysroot"];

const ESP: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";

/// The filesystems `storage.format` writes.
pub const FORMAT_TYPES: &[&str] = &["ext4", "ext3", "ext2", "xfs", "btrfs", "vfat", "exfat", "ntfs", "f2fs"];

/// What a change is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    Mount,
    Unmount,
    Unlock,
    Lock,
    Eject,
    PowerOff,
    Format,
    CreatePartition,
}

impl Verb {
    /// Destroys what is on the device: carried out only as planned, and confirmed.
    pub fn destructive(self) -> bool {
        matches!(self, Verb::Format | Verb::CreatePartition)
    }
}

/// A change, as the guard reads it. A passphrase is not part of it: the plan never sees one.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Mount { device: String, options: Option<String> },
    Unmount { device: String },
    Unlock { device: String },
    Lock { device: String },
    Eject { device: String },
    PowerOff { device: String },
    Format(FormatRequest),
    CreatePartition(PartitionRequest),
}

impl Action {
    pub fn verb(&self) -> Verb {
        match self {
            Action::Mount { .. } => Verb::Mount,
            Action::Unmount { .. } => Verb::Unmount,
            Action::Unlock { .. } => Verb::Unlock,
            Action::Lock { .. } => Verb::Lock,
            Action::Eject { .. } => Verb::Eject,
            Action::PowerOff { .. } => Verb::PowerOff,
            Action::Format(_) => Verb::Format,
            Action::CreatePartition(_) => Verb::CreatePartition,
        }
    }

    pub fn device(&self) -> &str {
        match self {
            Action::Mount { device, .. }
            | Action::Unmount { device }
            | Action::Unlock { device }
            | Action::Lock { device }
            | Action::Eject { device }
            | Action::PowerOff { device } => device,
            Action::Format(r) => &r.device,
            Action::CreatePartition(r) => &r.device,
        }
    }
}

/// Which devices a change may touch: the application's arguments, `--allow <pattern>` and
/// `--protect <pattern>`, each as many times as needed, matched against a device's node, `*` standing
/// for any run of characters.
///
/// A change is refused when the device, or any device on it or under it that the change reaches, is
/// protected; and, where the application allows some, when the device is not among them. A fixed disk is
/// formatted or partitioned only where the application names it with `--allow`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Policy {
    pub allow: Vec<String>,
    pub protect: Vec<String>,
}

impl Policy {
    pub fn from_args(args: &[String]) -> Self {
        let mut p = Policy::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--allow" => p.allow.extend(it.next().cloned()),
                "--protect" => p.protect.extend(it.next().cloned()),
                _ => {}
            }
        }
        p
    }

    fn allowed(&self, device: &str) -> bool {
        self.allow.iter().any(|p| matches(p, device))
    }

    fn protected(&self, device: &str) -> bool {
        self.protect.iter().any(|p| matches(p, device))
    }
}

/// Whether a name matches a pattern, `*` standing for any run of characters.
pub fn matches(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !name.starts_with(first) || !name.ends_with(last) || name.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &name[first.len()..name.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    true
}

/// What a change would do, and what blocks it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Plan {
    pub title: String,
    pub steps: Vec<String>,
    pub warnings: Vec<String>,
    /// Why the change is refused; none, and it would be attempted.
    pub blockers: Vec<String>,
    /// What a destructive command must carry as `confirm`: the device's node. Empty for the others.
    pub confirm: String,
    /// The device UDisks2 is handed: the encrypted device where an unlocked one was named to lock it.
    pub target: String,
}

impl Plan {
    pub fn allowed(&self) -> bool {
        self.blockers.is_empty()
    }

    pub fn text(&self) -> String {
        let mut s = format!("{}\n", self.title);
        for st in &self.steps {
            s.push_str(&format!("  - {st}\n"));
        }
        for w in &self.warnings {
            s.push_str(&format!("  ! {w}\n"));
        }
        for b in &self.blockers {
            s.push_str(&format!("  refused: {b}\n"));
        }
        s
    }
}

pub fn size(b: u64) -> String {
    let mut v = b as f64;
    for unit in ["B", "kB", "MB", "GB", "TB"] {
        if v < 1000.0 || unit == "TB" {
            return if unit == "B" { format!("{b} B") } else { format!("{v:.1} {unit}") };
        }
        v /= 1000.0;
    }
    unreachable!()
}

fn describe(d: &BlockDevice) -> String {
    let fs = d.fstype.as_ref().map(|f| format!(", {f}")).unwrap_or_default();
    let label = d.label.as_ref().map(|l| format!(", \"{l}\"")).unwrap_or_default();
    format!("{} ({}{fs}{label})", d.path, size(d.size))
}

/// Why a device, or anything on it or under it, holds the system.
pub fn system_holds(snap: &Snapshot, swaps: &[String], path: &str) -> Vec<String> {
    let mut why = vec![];
    for d in snap.with_descendants(path) {
        for mp in &d.mountpoints {
            if SYSTEM_MOUNTS.contains(&mp.as_str()) {
                why.push(format!("{} holds the system's {mp}", d.path));
            }
        }
        let esp = d.partition_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(ESP) || t.eq_ignore_ascii_case("0xef"));
        if esp {
            why.push(format!("{} is the EFI system partition", d.path));
        }
        if swaps.iter().any(|s| s == &d.path) {
            why.push(format!("{} is in use as swap", d.path));
        }
    }
    why
}

fn mounted_on(snap: &Snapshot, path: &str) -> Vec<String> {
    snap.with_descendants(path)
        .iter()
        .flat_map(|d| d.mountpoints.iter().map(move |m| format!("{} is mounted at {m}", d.path)))
        .collect()
}

fn unlocked_on(snap: &Snapshot, path: &str) -> Vec<String> {
    snap.with_descendants(path)
        .iter()
        .filter_map(|d| d.cleartext.as_ref().map(|c| format!("{} is unlocked as {c}: lock it first", d.path)))
        .collect()
}

fn removable(snap: &Snapshot, dev: &BlockDevice) -> bool {
    let root = snap.root_disk(dev);
    root.removable || snap.drive_of(root).is_some_and(|d| d.removable)
}

fn label_limit(fstype: &str) -> usize {
    match fstype {
        "ext4" | "ext3" | "ext2" => 16,
        "xfs" => 12,
        "vfat" => 11,
        "exfat" => 15,
        "ntfs" => 128,
        "btrfs" => 255,
        "f2fs" => 512,
        _ => 0,
    }
}

fn valid_options(o: &str) -> bool {
    !o.is_empty() && o.len() <= 256 && o.chars().all(|c| c.is_ascii_alphanumeric() || "_=,.:/-".contains(c))
}

/// The plan of a change; it never touches the host.
pub fn plan(snap: &Snapshot, swaps: &[String], policy: &Policy, action: &Action) -> Plan {
    let device = action.device();
    let mut p = Plan { target: device.to_string(), ..Default::default() };
    let Some(dev) = snap.device(device) else {
        p.title = format!("{:?} {device}", action.verb()).to_lowercase();
        p.blockers.push(format!("{device} is not a block device UDisks2 knows"));
        return p;
    };
    // The devices the change reaches: the whole drive for an eject or a power-off.
    let reach = match action {
        Action::Eject { .. } | Action::PowerOff { .. } => snap.root_disk(dev).path.clone(),
        Action::Lock { .. } if dev.kind == Kind::Crypt => dev.parent.clone().unwrap_or_else(|| device.to_string()),
        _ => device.to_string(),
    };
    match action {
        Action::Mount { options, .. } => {
            p.title = format!("Mount {}", describe(dev));
            p.steps.push("UDisks2 mounts the filesystem where it chooses, under /run/media/<account>/".into());
            if let Some(o) = options {
                if valid_options(o) {
                    p.steps.push(format!("with the options {o}"));
                } else {
                    p.blockers.push("the mount options hold characters other than letters, digits and _=,.:/-".into());
                }
            }
            if dev.usage.as_deref() == Some("crypto") {
                p.blockers.push("the device is encrypted: unlock it, and mount what it unlocks to".into());
            } else if dev.usage.as_deref() != Some("filesystem") {
                p.blockers.push("no filesystem is recognised on the device".into());
            }
            if !dev.mountpoints.is_empty() {
                p.blockers.push(format!("it is mounted already, at {}", dev.mountpoints.join(", ")));
            }
        }
        Action::Unmount { .. } => {
            p.title = format!("Unmount {}", describe(dev));
            p.steps.push("UDisks2 unmounts the filesystem, never by force".into());
            if dev.mountpoints.is_empty() {
                p.blockers.push("it is not mounted".into());
            }
            for mp in dev.mountpoints.iter().filter(|m| SYSTEM_MOUNTS.contains(&m.as_str())) {
                p.blockers.push(format!("{mp} is the system's"));
            }
        }
        Action::Unlock { .. } => {
            p.title = format!("Unlock {}", describe(dev));
            p.steps.push("UDisks2 unlocks the device with the passphrase the command carries".into());
            if dev.usage.as_deref() != Some("crypto") {
                p.blockers.push("the device is not encrypted".into());
            }
            if let Some(c) = &dev.cleartext {
                p.blockers.push(format!("it is unlocked already, as {c}"));
            }
        }
        Action::Lock { .. } => {
            let encrypted = snap.device(&reach).filter(|d| d.usage.as_deref() == Some("crypto"));
            p.target = reach.clone();
            p.title = format!("Lock {}", describe(encrypted.unwrap_or(dev)));
            p.steps.push("UDisks2 locks the device: what it unlocked to is gone until it is unlocked again".into());
            match encrypted {
                None => p.blockers.push("the device is not encrypted".into()),
                Some(e) => match &e.cleartext {
                    None => p.blockers.push("it is locked already".into()),
                    Some(c) => p.blockers.extend(mounted_on(snap, c)),
                },
            }
        }
        Action::Eject { .. } | Action::PowerOff { .. } => {
            let off = matches!(action, Action::PowerOff { .. });
            let disk = snap.root_disk(dev);
            p.title = format!("{} {}", if off { "Power off" } else { "Eject" }, describe(disk));
            p.steps.push(if off {
                "UDisks2 powers the drive off: it is stopped and cut from its bus until it is plugged in again".into()
            } else {
                "UDisks2 ejects the media: a tray opens, a card is released".into()
            });
            if !removable(snap, dev) {
                p.blockers.push("the drive is not removable".into());
            }
            p.blockers.extend(mounted_on(snap, &reach));
            p.blockers.extend(unlocked_on(snap, &reach));
            match snap.drive_of(disk) {
                Some(d) if off && !d.can_power_off => p.blockers.push("the drive cannot be powered off".into()),
                Some(d) if !off && !d.ejectable => p.blockers.push("the drive cannot eject".into()),
                Some(_) => {}
                None => p.blockers.push("the device is on no drive UDisks2 knows".into()),
            }
        }
        Action::Format(r) => {
            p.confirm = device.to_string();
            p.title = format!("Format {} as {}", describe(dev), r.fstype);
            let label = r.label.as_ref().map(|l| format!(", labelled \"{l}\"")).unwrap_or_default();
            p.steps.push(format!("UDisks2 writes a new {} filesystem{label}", r.fstype));
            p.steps.push("everything on the device is lost".into());
            if dev.partition_table.is_some() {
                p.warnings.push("the device is a whole disk with a partition table: every partition on it is lost".into());
            }
            if !FORMAT_TYPES.contains(&r.fstype.as_str()) {
                p.blockers.push(format!("{} is not among the filesystems written: {}", r.fstype, FORMAT_TYPES.join(", ")));
            } else if let Some(l) = &r.label {
                if l.chars().count() > label_limit(&r.fstype) {
                    p.blockers.push(format!("a {} label holds at most {} characters", r.fstype, label_limit(&r.fstype)));
                }
                if l.chars().any(char::is_control) {
                    p.blockers.push("the label holds a control character".into());
                }
            }
            destructive(snap, swaps, policy, dev, &mut p);
        }
        Action::CreatePartition(r) => {
            p.confirm = device.to_string();
            p.title = format!("Create a partition on {}", describe(dev));
            let at = if r.offset == 0 { "at the first free place".to_string() } else { format!("at byte {}", r.offset) };
            let size = if r.size == 0 { "as large as the free space".to_string() } else { size(r.size) };
            p.steps.push(format!("UDisks2 adds a partition {at}, {size}{}", if r.name.is_empty() { String::new() } else { format!(", named \"{}\"", r.name) }));
            p.steps.push("the partition table changes; the new partition is not formatted".into());
            if dev.parent.is_some() || !matches!(dev.kind, Kind::Disk | Kind::Loop) {
                p.blockers.push("the device is not a whole disk".into());
            } else if dev.partition_table.is_none() {
                p.blockers.push("the disk carries no partition table".into());
            }
            if r.offset.checked_add(r.size).is_none_or(|end| end > dev.size) {
                p.blockers.push("the offset and the size reach past the end of the disk".into());
            }
            destructive(snap, swaps, policy, dev, &mut p);
        }
    }
    // The system first, then what the application said.
    if !matches!(action, Action::Format(_) | Action::CreatePartition(_)) && action.verb() != Verb::Mount {
        p.blockers.extend(system_holds(snap, swaps, &reach));
    }
    for d in snap.with_descendants(&reach) {
        if policy.protected(&d.path) {
            p.blockers.push(format!("{} is protected by the application", d.path));
        }
    }
    if !policy.allow.is_empty() && !policy.allowed(device) {
        p.blockers.push(format!("{device} is not among the devices the application allows"));
    }
    p.blockers.dedup();
    p
}

fn destructive(snap: &Snapshot, swaps: &[String], policy: &Policy, dev: &BlockDevice, p: &mut Plan) {
    if dev.read_only {
        p.blockers.push("the device is read-only".into());
    }
    p.blockers.extend(mounted_on(snap, &dev.path));
    p.blockers.extend(unlocked_on(snap, &dev.path));
    p.blockers.extend(system_holds(snap, swaps, &dev.path));
    if !removable(snap, dev) {
        if policy.allowed(&dev.path) {
            p.warnings.push("the device is on a fixed disk, which the application allows".into());
        } else {
            p.blockers.push("the device is on a fixed disk, and only one the application names with --allow is changed".into());
        }
    }
}

/// What a plan says it does, as 16 hex digits: the same digest is the same change on the same devices.
pub fn digest(action: &Action, plan: &Plan) -> String {
    let text = json!([action, plan.title, plan.steps, plan.warnings, plan.blockers, plan.confirm, plan.target]).to_string();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Drive;

    fn dev(path: &str, kind: Kind, parent: Option<&str>) -> BlockDevice {
        let mut d = BlockDevice::new(path, kind);
        d.size = 1 << 30;
        d.parent = parent.map(String::from);
        d
    }

    /// nvme0n1 fixed (ESP, root, swap, a spare partition); sdb a stick with sdb1 vfat and sdb2 mounted;
    /// sdc an empty stick with a GPT.
    fn host() -> (Snapshot, Vec<String>) {
        let mut nvme = dev("/dev/nvme0n1", Kind::Disk, None);
        nvme.partition_table = Some("gpt".into());
        let mut esp = dev("/dev/nvme0n1p1", Kind::Partition, Some("/dev/nvme0n1"));
        esp.partition_type = Some(ESP.into());
        let mut root = dev("/dev/nvme0n1p2", Kind::Partition, Some("/dev/nvme0n1"));
        root.mountpoints = vec!["/".into()];
        let swap = dev("/dev/nvme0n1p3", Kind::Partition, Some("/dev/nvme0n1"));
        let spare = dev("/dev/nvme0n1p4", Kind::Partition, Some("/dev/nvme0n1"));
        let stick = |p: &str, parent: Option<&str>, drive: &str| {
            let mut d = dev(p, if parent.is_some() { Kind::Partition } else { Kind::Disk }, parent);
            d.removable = true;
            d.drive = Some(drive.into());
            d
        };
        let mut sdb = stick("/dev/sdb", None, "usb");
        sdb.partition_table = Some("dos".into());
        let mut sdb1 = stick("/dev/sdb1", Some("/dev/sdb"), "usb");
        sdb1.usage = Some("filesystem".into());
        sdb1.fstype = Some("vfat".into());
        let mut sdb2 = stick("/dev/sdb2", Some("/dev/sdb"), "usb");
        sdb2.usage = Some("filesystem".into());
        sdb2.mountpoints = vec!["/run/media/u/x".into()];
        let mut sdc = stick("/dev/sdc", None, "usb2");
        sdc.partition_table = Some("gpt".into());
        let drive = |id: &str| Drive { id: id.into(), removable: true, ejectable: true, can_power_off: true, ..Default::default() };
        let snap = Snapshot { drives: vec![drive("usb"), drive("usb2")], devices: vec![nvme, esp, root, swap, spare, sdb, sdb1, sdb2, sdc] };
        (snap, vec!["/dev/nvme0n1p3".into()])
    }

    fn format(device: &str) -> Action {
        Action::Format(FormatRequest { device: device.into(), fstype: "ext4".into(), label: Some("L".into()) })
    }

    #[test]
    fn the_system_is_never_formatted_whatever_the_application_allows() {
        let (s, w) = host();
        let all = Policy { allow: vec!["*".into()], protect: vec![] };
        for d in ["/dev/nvme0n1", "/dev/nvme0n1p1", "/dev/nvme0n1p2", "/dev/nvme0n1p3"] {
            assert!(!plan(&s, &w, &all, &format(d)).allowed(), "{d}");
        }
        assert!(plan(&s, &w, &all, &format("/dev/nvme0n1p3")).blockers.iter().any(|b| b.contains("swap")));
        assert!(plan(&s, &w, &all, &format("/dev/nvme0n1p1")).blockers.iter().any(|b| b.contains("EFI")));
    }

    #[test]
    fn a_fixed_disk_is_formatted_only_where_the_application_names_it() {
        let (s, w) = host();
        let p = plan(&s, &w, &Policy::default(), &format("/dev/nvme0n1p4"));
        assert!(p.blockers.iter().any(|b| b.contains("--allow")), "{}", p.text());
        let p = plan(&s, &w, &Policy { allow: vec!["/dev/nvme0n1p4".into()], protect: vec![] }, &format("/dev/nvme0n1p4"));
        assert!(p.allowed(), "{}", p.text());
        assert_eq!(p.confirm, "/dev/nvme0n1p4");
    }

    #[test]
    fn what_is_mounted_on_a_device_or_under_it_blocks_it() {
        let (s, w) = host();
        let p = plan(&s, &w, &Policy::default(), &format("/dev/sdb"));
        assert!(p.blockers.iter().any(|b| b.contains("/dev/sdb2 is mounted")), "{}", p.text());
        assert!(!plan(&s, &w, &Policy::default(), &Action::PowerOff { device: "/dev/sdb1".into() }).allowed());
        assert!(plan(&s, &w, &Policy::default(), &Action::PowerOff { device: "/dev/sdc".into() }).allowed());
        assert!(plan(&s, &w, &Policy::default(), &format("/dev/sdc")).allowed());
    }

    #[test]
    fn the_application_protects_and_allows() {
        let (s, w) = host();
        let protect = Policy { allow: vec![], protect: vec!["/dev/sdb2".into()] };
        let p = plan(&s, &w, &protect, &Action::Eject { device: "/dev/sdb1".into() });
        assert!(p.blockers.iter().any(|b| b == "/dev/sdb2 is protected by the application"), "{}", p.text());
        let only = Policy { allow: vec!["/dev/sdc*".into()], protect: vec![] };
        assert!(!plan(&s, &w, &only, &Action::Mount { device: "/dev/sdb1".into(), options: None }).allowed());
        assert!(plan(&s, &w, &only, &format("/dev/sdc")).allowed());
        assert!(matches("/dev/sd*1", "/dev/sdb1") && !matches("/dev/sd*1", "/dev/sdb2") && matches("*", ""));
        assert_eq!(Policy::from_args(&["--allow".into(), "a".into(), "--x".into(), "--protect".into(), "b".into()]), Policy { allow: vec!["a".into()], protect: vec!["b".into()] });
    }

    #[test]
    fn mount_unmount_and_their_reasons() {
        let (s, w) = host();
        let none = Policy::default();
        let m = |d: &str, o: Option<&str>| Action::Mount { device: d.into(), options: o.map(String::from) };
        assert!(plan(&s, &w, &none, &m("/dev/sdb1", Some("ro,noexec"))).allowed());
        assert!(!plan(&s, &w, &none, &m("/dev/sdb1", Some("ro;rm -rf /"))).allowed());
        assert!(!plan(&s, &w, &none, &m("/dev/sdb2", None)).allowed(), "mounted already");
        assert!(!plan(&s, &w, &none, &m("/dev/sdc", None)).allowed(), "no filesystem");
        assert!(plan(&s, &w, &none, &Action::Unmount { device: "/dev/sdb2".into() }).allowed());
        assert!(!plan(&s, &w, &none, &Action::Unmount { device: "/dev/nvme0n1p2".into() }).allowed(), "the root");
        assert!(!plan(&s, &w, &none, &Action::Unmount { device: "/dev/nope".into() }).allowed());
    }

    #[test]
    fn a_partition_goes_on_a_whole_disk_with_a_table_and_inside_it() {
        let (s, w) = host();
        let none = Policy::default();
        let part = |d: &str, size: u64| {
            Action::CreatePartition(PartitionRequest { device: d.into(), offset: 0, size, r#type: String::new(), name: String::new() })
        };
        assert!(plan(&s, &w, &none, &part("/dev/sdc", 1 << 20)).allowed());
        assert!(!plan(&s, &w, &none, &part("/dev/sdc", 1 << 40)).allowed());
        assert!(!plan(&s, &w, &none, &part("/dev/sdb1", 1 << 20)).allowed());
    }

    #[test]
    fn the_digest_changes_with_the_plan() {
        let (s, w) = host();
        let a = plan(&s, &w, &Policy::default(), &format("/dev/sdc"));
        let other = Action::Format(FormatRequest { device: "/dev/sdc".into(), fstype: "vfat".into(), label: None });
        let b = plan(&s, &w, &Policy::default(), &other);
        assert_eq!(digest(&format("/dev/sdc"), &a).len(), 16);
        assert_ne!(digest(&format("/dev/sdc"), &a), digest(&other, &b));
    }
}
