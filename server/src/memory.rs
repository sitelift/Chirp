//! Giving card memory back after a long dictation.
//!
//! onnxruntime's CUDA provider keeps a memory arena that grows, in doubling
//! steps, as a dictation's decodes get longer, and never returns it.
//! sherpa-onnx 1.12.36 exposes no setting for it; 2.0's arena options made
//! it worse (docs/v2/SERVER.md has the measurements). The card is shared
//! with other programs, so after a dictation that left the recognizer's card
//! memory above a threshold, the server builds the recognizer again in the
//! background: dropping it frees the arena, and a fresh one holds only what
//! loading and warming up need.
//!
//! The old recognizer is dropped before the new one loads, so the two never
//! hold the card together. A dictation that starts meanwhile gets `ready`
//! at once and its audio is received as always; its live decodes wait until
//! the new recognizer is there (about 2 s), and `stop` waits for it if it
//! comes before that.
use crate::engine::Recognizer;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Builds a recognizer like the one the server started with.
pub type Build = Box<dyn Fn() -> Result<Arc<dyn Recognizer>, String> + Send + Sync>;
/// This process's card memory in bytes, when it can be known.
pub type Probe = Box<dyn Fn() -> Option<u64> + Send + Sync>;

/// Idle, the recognizer holds about 3.6 GB; the arena grows in steps of
/// 1 and 2 GiB (to about 4.6, 6.7 and 8.7 GB). 4 GiB rebuilds after the
/// first step: a threshold near 4.5 GB would sit a few megabytes under it
/// and flip on noise.
pub const DEFAULT_REBUILD_ABOVE_MB: u64 = 4096;

/// When and how to rebuild the recognizer.
pub struct Renew {
    pub above_bytes: u64,
    pub build: Build,
    pub probe: Probe,
}

/// The current recognizer, or none while it is being loaded or rebuilt.
pub struct Current {
    tx: watch::Sender<Option<Arc<dyn Recognizer>>>,
}

impl Current {
    pub fn new(recognizer: Arc<dyn Recognizer>) -> Self {
        Current { tx: watch::Sender::new(Some(recognizer)) }
    }

    /// No recognizer yet: the server loads it in the background at start
    /// and puts it here with `set`.
    pub fn empty() -> Self {
        Current { tx: watch::Sender::new(None) }
    }

    pub fn set(&self, recognizer: Arc<dyn Recognizer>) {
        self.tx.send_replace(Some(recognizer));
    }

    /// The recognizer if it is there now.
    pub fn now(&self) -> Option<Arc<dyn Recognizer>> {
        self.tx.borrow().clone()
    }

    /// The recognizer, waiting up to `limit` for a load or rebuild to finish.
    pub async fn wait(&self, limit: Duration) -> Result<Arc<dyn Recognizer>, String> {
        let mut rx = self.tx.subscribe();
        let found = match tokio::time::timeout(limit, rx.wait_for(Option::is_some)).await {
            Ok(Ok(r)) => r.clone(),
            _ => None,
        };
        found.ok_or_else(|| "The recognizer is not ready.".into())
    }

    /// After a dictation, while it still holds the recognizer's slot (so no
    /// other dictation holds the recognizer): if its card memory is above
    /// the threshold, take it out and rebuild it in the background.
    pub fn renew_if_needed(self: &Arc<Self>, renew: &Arc<Renew>) {
        let Some(used) = (renew.probe)() else { return };
        if used <= renew.above_bytes {
            return;
        }
        let Some(old) = self.tx.send_replace(None) else { return };
        let (current, renew) = (self.clone(), renew.clone());
        tokio::task::spawn_blocking(move || {
            let start = Instant::now();
            drop(old);
            let freed = (renew.probe)();
            loop {
                match (renew.build)() {
                    Ok(new) => {
                        current.tx.send_replace(Some(new));
                        log::info!(
                            "recognizer rebuilt to return card memory: {} MB before, {} MB without it, {} MB after; {:.0} ms",
                            used >> 20,
                            freed.map_or("?".into(), |b| (b >> 20).to_string()),
                            (renew.probe)().map_or("?".into(), |b| (b >> 20).to_string()),
                            crate::engine::ms(start)
                        );
                        return;
                    }
                    Err(e) => {
                        log::error!("rebuilding the recognizer failed: {e}; trying again in 10 s");
                        std::thread::sleep(Duration::from_secs(10));
                    }
                }
            }
        });
    }
}

/// This process's memory on the NVIDIA cards, from the driver's management
/// library (NVML). Inside a container the driver reports the container's
/// process IDs, so this works there too. `None` without NVML.
pub fn card_memory() -> Option<u64> {
    let nvml = nvml()?;
    let pid = std::process::id();
    let mut total = 0;
    // SAFETY: NVML calls with valid handles and buffers of the stated size.
    unsafe {
        let mut count = 0u32;
        if (nvml.device_count)(&mut count) != 0 {
            return None;
        }
        for i in 0..count {
            let mut device = std::ptr::null_mut();
            if (nvml.device_by_index)(i, &mut device) != 0 {
                continue;
            }
            let mut infos = vec![ProcessInfo::default(); 64];
            let mut n = infos.len() as u32;
            let code = (nvml.compute_processes)(device, &mut n, infos.as_mut_ptr());
            if code != 0 {
                continue;
            }
            total += infos[..n as usize].iter().filter(|p| p.pid == pid).map(|p| p.used).sum::<u64>();
        }
    }
    Some(total)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessInfo {
    pid: u32,
    used: u64,
    gpu_instance: u32,
    compute_instance: u32,
}

type Device = *mut std::ffi::c_void;

struct Nvml {
    device_count: unsafe extern "C" fn(*mut u32) -> i32,
    device_by_index: unsafe extern "C" fn(u32, *mut Device) -> i32,
    compute_processes: unsafe extern "C" fn(Device, *mut u32, *mut ProcessInfo) -> i32,
}

fn nvml() -> Option<&'static Nvml> {
    static NVML: OnceLock<Option<Nvml>> = OnceLock::new();
    NVML.get_or_init(|| {
        // SAFETY: the documented NVML entry points with their C signatures;
        // the library stays loaded for the life of the process.
        unsafe {
            let lib = libloading::Library::new("libnvidia-ml.so.1").ok()?;
            let init: libloading::Symbol<unsafe extern "C" fn() -> i32> = lib.get(b"nvmlInit_v2\0").ok()?;
            if init() != 0 {
                return None;
            }
            let nvml = Nvml {
                device_count: *lib.get(b"nvmlDeviceGetCount_v2\0").ok()?,
                device_by_index: *lib.get(b"nvmlDeviceGetHandleByIndex_v2\0").ok()?,
                compute_processes: *lib.get(b"nvmlDeviceGetComputeRunningProcesses_v3\0").ok()?,
            };
            std::mem::forget(lib);
            Some(nvml)
        }
    })
    .as_ref()
}
