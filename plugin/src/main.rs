//! storage: the host's drives, block devices, mounts, free space and I/O as a Yoke Plugin unit.
//!
//!   storage [--backend udisks2|kernel] [--allow <pattern>]... [--protect <pattern>]... [--io-interval-ms N]
//!           [--usage-interval-ms N] [--space-low-percent N] [--history-seconds N] [--history-step-ms N]
//!
//! The backend is UDisks2 where it answers and the kernel, read-only, where it does not, unless the
//! application names one.
//!
//! The patterns name the devices a command may change and those it never does, by their node, `*`
//! standing for any run of characters. The intervals are how often `storage.io` and `storage.usage` read
//! while they flow; below the share of free space a filesystem is reported low. The history, off unless
//! `--history-seconds` is given, reads the disks' I/O every `--history-step-ms` whether or not anyone
//! watches.

use std::sync::Arc;
use std::time::Duration;

use storage::backend::sysfs::Kernel;
use storage::backend::udisks::Udisks;
use storage::backend::StorageBackend;
use storage::plugin::{declaration, handle, Config, Storage, IO, USAGE};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::time::MissedTickBehavior;
use yoke_sdk::plugin::{start, Event};

/// UDisks2 says one change in several signals; the Plugin reads again at most this often.
const SETTLE: Duration = Duration::from_millis(300);

#[tokio::main]
async fn main() {
    // `storage --manifest` prints the Manifest the declaration generates, which the bundle carries.
    if std::env::args().nth(1).as_deref() == Some("--manifest") {
        print!("{}", declaration().manifest());
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (config, unread) = Config::from_args(&args);
    let unit = match start(&declaration()).await {
        Ok(unit) => Arc::new(unit),
        Err(err) => {
            eprintln!("storage: {err}");
            std::process::exit(1);
        }
    };
    let named = args.iter().position(|a| a == "--backend").and_then(|i| args.get(i + 1)).map(String::as_str);
    let kernel = || Kernel::connect().map(|b| b as Arc<dyn StorageBackend>);
    let backend = match named {
        Some("kernel") => kernel(),
        Some("udisks2") => Udisks::connect().await.map(|b| b as Arc<dyn StorageBackend>),
        _ => match Udisks::connect().await {
            Ok(b) => Ok(b as Arc<dyn StorageBackend>),
            Err(_) => kernel(),
        },
    };
    let unread: Vec<String> = match named {
        Some(n) if n != "kernel" && n != "udisks2" => {
            let mut u = unread;
            u.push(format!("--backend takes udisks2 or kernel, not {n}"));
            u
        }
        _ => unread,
    };
    let mut said = backend.as_ref().ok().map(|b| b.subscribe());
    let storage = Storage::new(backend, config);
    if let Err(err) = storage.refresh(unit.as_ref()).await {
        eprintln!("storage: {err}");
    }
    let unread = if unread.is_empty() { String::new() } else { format!("; left at their defaults: {}", unread.join("; ")) };
    let graded = |storage: &Storage| {
        let (grade, line) = storage.health();
        let grade = if unread.is_empty() { grade } else { grade.max(20) };
        (grade, format!("{line}{unread}"))
    };
    let mut health = graded(&storage);
    if let Err(err) = unit.health(health.0, &health.1).await {
        eprintln!("storage: {err}");
    }
    let mut io_tick = tokio::time::interval(storage.config().io_interval);
    let mut usage_tick = tokio::time::interval(storage.config().usage_interval);
    // After a suspension the missed readings are skipped, not caught up in a burst.
    io_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    usage_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // The history, where the application keeps one, reads on a clock of its own.
    let mut history_tick = tokio::time::interval(storage.config().history_step);
    history_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("storage listens for SIGTERM");
    loop {
        tokio::select! {
            event = unit.next() => match event {
                None | Some(Event::Ended(_)) => return,
                Some(Event::Activated(a)) => {
                    if let Err(err) = storage.activated(unit.as_ref(), &a.stream).await {
                        eprintln!("storage: {err}");
                    }
                }
                Some(Event::Stopped { stream }) => storage.stopped(&stream),
                // Each on its own task: a format that takes its time holds no other question or command.
                Some(event) => {
                    let (unit, storage) = (unit.clone(), storage.clone());
                    tokio::spawn(async move {
                        if let Err(err) = handle(unit.as_ref(), &event, &storage).await {
                            eprintln!("storage: {err}");
                        }
                    });
                }
            },
            ev = async { match said.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => match ev {
                Ok(()) | Err(RecvError::Lagged(_)) => {
                    // Whatever else arrives meanwhile is the same change.
                    tokio::time::sleep(SETTLE).await;
                    if let Some(rx) = said.as_mut() {
                        while !matches!(rx.try_recv(), Err(TryRecvError::Empty | TryRecvError::Closed)) {}
                    }
                    if let Err(err) = storage.refresh(unit.as_ref()).await {
                        eprintln!("storage: {err}");
                    }
                    let now = graded(&storage);
                    if now != health {
                        health = now;
                        let _ = unit.health(health.0, &health.1).await;
                    }
                }
                Err(RecvError::Closed) => {
                    said = None;
                    let _ = unit.health(50, "the backend can no longer tell a change").await;
                }
            },
            // The readings are taken only while their stream flows.
            _ = io_tick.tick() => {
                if storage.flows(IO) {
                    let _ = storage.read_io(unit.as_ref()).await;
                }
            }
            _ = usage_tick.tick() => {
                if storage.flows(USAGE) {
                    let _ = storage.read_usage(unit.as_ref()).await;
                }
            }
            _ = history_tick.tick(), if storage.keeps_history() => {
                let _ = storage.read_history();
            }
            _ = term.recv() => {
                // Asked to stop: close the Session in order, and leave once it has ended.
                let _ = unit.close().await;
                while let Some(event) = unit.next().await {
                    if matches!(event, Event::Ended(_)) {
                        break;
                    }
                }
                return;
            }
        }
    }
}
