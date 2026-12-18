//! Opt-in OS measurements, independent of session locks and collector delivery.
mod cgroup;
mod gpu;

use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sysinfo::{DiskRefreshKind, Disks, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::sync::Mutex;

const DEADLINE: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Resources {
    sampler: Arc<Mutex<Sampler>>,
}

#[derive(Default)]
struct Sampler {
    system: Option<System>,
    disks: Option<Disks>,
    previous: Option<Instant>,
}

impl Resources {
    pub(super) async fn sample(&self) -> Value {
        // Moving the guard into the blocking worker also bounds outstanding work
        // if an OS query outlives its caller's deadline or cancellation.
        let sampler = Arc::clone(&self.sampler);
        let Ok(mut sampler) = sampler.try_lock_owned() else {
            return unavailable("busy");
        };
        let worker = tokio::task::spawn_blocking(move || {
            let value = sampler.sample();
            (sampler, value)
        });
        let (measured, gpu) = tokio::join!(tokio::time::timeout(DEADLINE, worker), gpu::sample());
        let mut measured = match measured {
            Ok(Ok((_sampler, value))) => value,
            Ok(Err(_)) => unavailable("measurement_failed"),
            Err(_) => unavailable("timeout"),
        };
        // The blocking worker owns any uncancellable DRM reads. A failed command
        // uses its fallback; successful NVIDIA counters take precedence.
        if (gpu.get("status").and_then(Value::as_str) != Some("unavailable")
            || measured.get("gpu").is_none_or(Value::is_null))
            && let Some(measured) = measured.as_object_mut()
        {
            measured.insert("gpu".into(), gpu);
        }
        measured
    }
}

impl Sampler {
    fn sample(&mut self) -> Value {
        let system = match self.system.as_mut() {
            Some(system) => system,
            None => match System::new() {
                Ok(system) => self.system.insert(system),
                Err(_) => return unavailable("system_unavailable"),
            },
        };
        let disks = match self.disks.as_mut() {
            Some(disks) => Some(disks),
            None => match Disks::new() {
                Ok(disks) => Some(self.disks.insert(disks)),
                Err(_) => None,
            },
        };
        let now = Instant::now();
        let interval = self.previous.map(|previous| now.duration_since(previous));
        // Manual sends can be closer together than the OS CPU sampling window.
        let ready = interval.is_some_and(|elapsed| elapsed >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        if interval.is_none() || ready {
            system.refresh_cpu_usage();
            self.previous = Some(now);
        }
        system.refresh_memory();
        let pid = sysinfo::get_current_pid().ok();
        let updated = if let Some(pid) = pid {
            if interval.is_none() || ready {
                system.refresh_processes_specifics(
                    ProcessesToUpdate::Some(&[pid]),
                    true,
                    ProcessRefreshKind::nothing()
                        .without_tasks()
                        .with_memory()
                        .with_disk_usage()
                        .with_cpu(),
                ) > 0
            } else {
                // Even a non-CPU sysinfo refresh advances Linux process CPU
                // baselines. Reuse process counters during the short CPU window.
                system.process(pid).is_some()
            }
        } else {
            false
        };
        let gateway = pid
            .filter(|_| updated)
            .and_then(|pid| system.process(pid))
            .map(|process| {
                let io = process.disk_usage();
                json!({
                    "cpu_percent": ready.then(|| process.cpu_usage()),
                    "cpu_time_ms": process.accumulated_cpu_time(),
                    "resident_memory_bytes": process.memory(),
                    "read_bytes_total": io.total_read_bytes,
                    "written_bytes_total": io.total_written_bytes,
                })
            });
        let disks: Vec<_> = if let Some(disks) = disks {
            disks.refresh_specifics(true, DiskRefreshKind::nothing().with_io_usage());
            let mut seen = std::collections::BTreeSet::new();
            disks
                .iter()
                .filter(|disk| seen.insert(disk.name()))
                .take(64)
                .map(|disk| {
                    let io = disk.usage();
                    json!({"device": disk.name().to_string_lossy(),
                        "read_bytes_total": io.total_read_bytes, "written_bytes_total": io.total_written_bytes})
                })
                .collect()
        } else {
            Vec::new()
        };
        json!({
            "version": 1,
            "status": "ok",
            "measured_at_ms": chrono::Utc::now().timestamp_millis(),
            "sample_interval_ms": interval.map(|elapsed| elapsed.as_millis()),
            "host": {
                "cpu_percent": ready.then(|| system.global_cpu_usage()),
                "logical_cpus": system.cpus().len(),
                "memory_total_bytes": system.total_memory(),
                "memory_available_bytes": system.available_memory(),
                "swap_total_bytes": system.total_swap(),
                "swap_used_bytes": system.used_swap(),
                "uptime_seconds": System::uptime().ok(),
                "disks": disks,
            },
            "gateway": gateway,
            "container": cgroup::sample(),
            "gpu": gpu::fallback(),
        })
    }
}

fn unavailable(reason: &str) -> Value {
    json!({"status": "unavailable", "reason": reason})
}
