//! Darwin kernel-facing services of the loader.
//!
//! Extracted from loader.rs in the Cycle-16 architectural
//! refactoring (behaviour-preserving move; see
//! docs/decisions/ADR-0007-module-decomposition.md).
//!
//! Owns the modelled kernel/libSystem-facing surface:
//! CFRunLoop sources and wakeup bookkeeping, CF timers and
//! display links, GCD dispatch queues, dyld image enumeration,
//! mach/wall/media clocks and sleep, C++ guard variables,
//! process environment, os_log creation, and sysctlbyname.
//!
//! Guest memory ownership: LoadedImage (parent module) solely
//! owns the GuestMemory flat arena; every loader subsystem and
//! both execution backends borrow it through LoadedImage
//! methods. No subsystem caches raw guest pointers across
//! calls, and guest-memory layout constants live in
//! loader/guest_memory.rs.

/// Owned state of the darwin subsystem (Cycle-17 ownership pass):
/// previously flat fields on `LoadedImage`, now a cohesive
/// state-owning component borrowed through `LoadedImage`.
#[derive(Debug)]
pub(super) struct DarwinState {
    pub(super) main_runloop: Option<u64>,
    pub(super) runloop_stopped: bool,
    pub(super) runloop_wakeups: u64,
    pub(super) runloop_sources: i64,
    pub(super) start_instant: std::time::Instant,
    pub(super) media_time_offset: f64,
    pub(super) cf_timers: BTreeMap<u64, CfTimer>,
    pub(super) displaylinks: BTreeMap<u64, CfDisplayLink>,
    pub(super) cfdata_store: BTreeMap<u64, Vec<u8>>,
    pub(super) cfstring_store: BTreeMap<u64, String>,
    pub(super) cf_dictionaries: BTreeMap<u64, BTreeMap<u64, u64>>,
    pub(super) environ: BTreeMap<String, (String, u64)>,
    pub(super) main_queue: Option<u64>,
    pub(super) global_queue: Option<u64>,
    pub(super) main_queue_blocks: std::collections::VecDeque<u64>,
    pub(super) after_blocks: Vec<(f64, u64)>,
}

impl DarwinState {
    pub(super) fn new() -> Self {
        DarwinState {
            main_runloop: Default::default(),
            runloop_stopped: false,
            runloop_wakeups: 0,
            runloop_sources: 0,
            start_instant: std::time::Instant::now(),
            media_time_offset: 0.0,
            cf_timers: Default::default(),
            displaylinks: Default::default(),
            cfdata_store: Default::default(),
            cfstring_store: Default::default(),
            cf_dictionaries: Default::default(),
            environ: Default::default(),
            main_queue: Default::default(),
            global_queue: Default::default(),
            main_queue_blocks: Default::default(),
            after_blocks: Default::default(),
        }
    }
}

use std::collections::BTreeMap;

use super::{
    CfDisplayLink, CfTimer, DispatchQueueKind, LoadedImage, displaylink_due, timer_next_fire,
};

impl LoadedImage {
    /// The main run loop object: allocated once (32-byte CFType-shaped
    /// struct) and returned by both `CFRunLoopGetMain` and
    /// `CFRunLoopGetCurrent` in this single-threaded model.
    pub fn main_runloop(&mut self) -> Option<u64> {
        if let Some(rl) = self.darwin.main_runloop {
            return Some(rl);
        }
        let rl = self.alloc(32, 8)?;
        let isa = self.metadata_record(b"CFRunLoop");
        self.memory.write_u64(rl, isa).ok();
        self.memory.write_u64(rl + 8, 3).ok();
        self.darwin.main_runloop = Some(rl);
        Some(rl)
    }

    pub fn runloop_add_source(&mut self) -> u64 {
        self.darwin.runloop_sources += 1;
        0
    }

    pub fn runloop_remove_source(&mut self) -> u64 {
        self.darwin.runloop_sources -= 1;
        0
    }

    pub fn runloop_stop(&mut self) {
        self.darwin.runloop_stopped = true;
    }

    pub fn runloop_wake_up(&mut self) {
        self.darwin.runloop_wakeups += 1;
    }

    /// Consume the stopped flag: true exactly once after `Stop`.
    pub fn runloop_take_stopped(&mut self) -> bool {
        let stopped = self.darwin.runloop_stopped;
        self.darwin.runloop_stopped = false;
        stopped
    }

    pub fn runloop_take_wakeup(&mut self) -> bool {
        if self.darwin.runloop_wakeups > 0 {
            self.darwin.runloop_wakeups -= 1;
            true
        } else {
            false
        }
    }

    /// `CFRunLoopTimerCreate`: a timer object (not yet active until
    /// added to a run loop). Fire date is absolute host time.
    pub fn cf_timer_create(
        &mut self,
        fire_at: f64,
        interval: f64,
        callback: u64,
        info: u64,
    ) -> Option<u64> {
        let object = self.token_object("CFRunLoopTimer", 16)?;
        self.darwin.cf_timers.insert(
            object,
            CfTimer {
                fire_at,
                interval,
                callback,
                info,
                active: false,
            },
        );
        Some(object)
    }

    /// Mark a timer active (added to a run loop).
    pub fn cf_timer_activate(&mut self, object: u64) {
        if let Some(t) = self.darwin.cf_timers.get_mut(&object) {
            t.active = true;
        }
    }

    /// Earliest due active timer, consuming/rescheduling it.
    /// Zero-callback timers are consumed silently.
    pub fn due_timer(&mut self, now: f64) -> Option<(u64, u64)> {
        loop {
            let due = self
                .darwin
                .cf_timers
                .iter()
                .filter(|(_, t)| t.active && t.fire_at <= now)
                .min_by(|a, b| {
                    a.1.fire_at
                        .partial_cmp(&b.1.fire_at)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(id, _)| *id);
            let id = due?;
            let (callback, info, next) = {
                let t = self.darwin.cf_timers.get(&id)?;
                let next = timer_next_fire(t.fire_at, t.interval, now);
                (t.callback, t.info, next)
            };
            match next {
                Some(fire_at) => {
                    if let Some(t) = self.darwin.cf_timers.get_mut(&id) {
                        t.fire_at = fire_at;
                    }
                }
                None => {
                    if let Some(t) = self.darwin.cf_timers.get_mut(&id) {
                        t.active = false;
                    }
                }
            }
            if callback != 0 {
                return Some((callback, info));
            }
        }
    }

    /// `CADisplayLinkCreateWithTarget(target, selector)`.
    pub fn displaylink_create(&mut self, target: u64, sel_va: u64) -> Option<u64> {
        let sel = self.memory.read_cstring(sel_va).unwrap_or_default();
        let object = self.token_object("CADisplayLink", 16)?;
        self.darwin.displaylinks.insert(
            object,
            CfDisplayLink {
                target,
                sel,
                active: false,
                last_tick: self.ca_current_media_time(),
            },
        );
        Some(object)
    }

    pub fn displaylink_set_active(&mut self, object: u64, active: bool) {
        let now = self.ca_current_media_time();
        if let Some(d) = self.darwin.displaylinks.get_mut(&object) {
            d.active = active;
            if active {
                d.last_tick = now;
            }
        }
    }

    /// Next due active display link (target, selector, link id),
    /// advancing its tick clock.
    pub fn due_displaylink(&mut self, now: f64) -> Option<(u64, String, u64)> {
        for (id, link) in self.darwin.displaylinks.iter_mut() {
            if link.active && displaylink_due(link.last_tick, now) {
                link.last_tick = now;
                if !link.sel.is_empty() {
                    return Some((link.target, link.sel.clone(), *id));
                }
            }
        }
        None
    }

    /// Queue object for `kind`, allocated once per kind for the
    /// main/global singletons and per call for created queues.
    pub fn dispatch_queue(&mut self, kind: DispatchQueueKind) -> Option<u64> {
        match kind {
            DispatchQueueKind::Main => {
                if let Some(q) = self.darwin.main_queue {
                    return Some(q);
                }
                let q = self.token_object("OS_dispatch_queue", 16)?;
                self.darwin.main_queue = Some(q);
                Some(q)
            }
            DispatchQueueKind::Global => {
                if let Some(q) = self.darwin.global_queue {
                    return Some(q);
                }
                let q = self.token_object("OS_dispatch_queue", 16)?;
                self.darwin.global_queue = Some(q);
                Some(q)
            }
            DispatchQueueKind::Serial | DispatchQueueKind::Concurrent => {
                self.token_object("OS_dispatch_queue", 16)
            }
        }
    }

    pub fn dispatch_is_main_queue(&self, queue: u64) -> bool {
        self.darwin.main_queue == Some(queue)
    }

    /// Invoke pointer of a heap/stack block (the `invoke` field at
    /// offset 16 in the standard block layout).
    pub fn block_invoke(&self, block: u64) -> Option<u64> {
        self.memory.read_u64(block + 16).ok()
    }

    pub fn dispatch_enqueue_main(&mut self, block: u64) {
        self.darwin.main_queue_blocks.push_back(block);
    }

    pub fn dispatch_pop_main_block(&mut self) -> Option<u64> {
        self.darwin.main_queue_blocks.pop_front()
    }

    pub fn dispatch_after_insert(&mut self, deadline_secs: f64, block: u64) {
        self.darwin.after_blocks.push((deadline_secs, block));
    }

    pub fn dispatch_pop_due_after(&mut self, now: f64) -> Option<u64> {
        let pos = self
            .darwin
            .after_blocks
            .iter()
            .position(|(d, _)| *d <= now)?;
        Some(self.darwin.after_blocks.remove(pos).1)
    }

    /// Monotonic nanoseconds for `dispatch_time`.
    pub fn dispatch_now_ns(&self) -> u64 {
        (self.ca_current_media_time() * 1e9) as u64
    }

    /// `dispatch_queue_create(label, attr)`: concurrent when attr
    /// is the `__dispatch_queue_attr_concurrent` data symbol value.
    pub fn dispatch_queue_create(&mut self, attr: u64) -> Option<u64> {
        let concurrent_addr = self
            .binds
            .iter()
            .find(|(_, b)| b.symbol == "__dispatch_queue_attr_concurrent")
            .map(|(slot, _)| *slot)
            .and_then(|slot| self.bind_load_value(slot))
            .unwrap_or(0);
        let kind = if attr != 0 && attr == concurrent_addr {
            DispatchQueueKind::Concurrent
        } else {
            DispatchQueueKind::Serial
        };
        self.dispatch_queue(kind)
    }

    /// `_dyld_image_count()`: number of loaded images (main +
    /// embedded frameworks, in dyld order).
    pub fn dyld_image_count(&self) -> u64 {
        self.dyld_images.len() as u64
    }

    /// `_dyld_get_image_header(i)`: mach_header VA of image `i`, or
    /// 0 when out of range.
    pub fn dyld_image_header(&self, index: u64) -> u64 {
        self.dyld_images
            .get(index as usize)
            .map(|&(base, _, _)| base)
            .unwrap_or(0)
    }

    /// `_dyld_get_image_vmaddr_slide(i)`: slide of image `i`.
    pub fn dyld_image_slide(&self, index: u64) -> u64 {
        self.dyld_images
            .get(index as usize)
            .map(|&(_, slide, _)| slide)
            .unwrap_or(0)
    }

    /// `_dyld_get_image_name(i)`: freshly allocated C string with
    /// image `i`'s modelled path/name, or 0 when out of range.
    pub fn dyld_image_name(&mut self, index: u64) -> u64 {
        let Some((_, _, name)) = self.dyld_images.get(index as usize).cloned() else {
            return 0;
        };
        let mut bytes = name.into_bytes();
        bytes.push(0);
        match self.alloc(bytes.len() as u64, 8) {
            Some(ptr) => {
                self.memory.write_bytes(ptr, &bytes).ok();
                ptr
            }
            None => 0,
        }
    }

    /// Elapsed host time in seconds (`CACurrentMediaTime`), plus
    /// any virtual advance applied while the run loop was idle.
    pub fn ca_current_media_time(&self) -> f64 {
        self.darwin.start_instant.elapsed().as_secs_f64() + self.darwin.media_time_offset
    }

    /// Earliest future due time among active CF timers and
    /// dispatch_after main-queue blocks, if any.
    pub fn next_due_media_time(&self) -> Option<f64> {
        let timer = self
            .darwin
            .cf_timers
            .values()
            .filter(|t| t.active)
            .map(|t| t.fire_at)
            .reduce(f64::min);
        let after = self
            .darwin
            .after_blocks
            .iter()
            .map(|(d, _)| *d)
            .reduce(f64::min);
        match (timer, after) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Advance the virtual media clock to at least `to` seconds.
    pub fn advance_media_clock(&mut self, to: f64) {
        let elapsed = self.darwin.start_instant.elapsed().as_secs_f64();
        if to > elapsed + self.darwin.media_time_offset {
            self.darwin.media_time_offset = to - elapsed;
        }
    }

    /// Host monotonic time in nanoseconds since load; backs both
    /// `mach_absolute_time` (timebase numer=denom=1 in this model) and
    /// `mach_continuous_time` (continuous clock, nanoseconds).
    pub fn mach_time_ns(&self) -> u64 {
        (self.ca_current_media_time() * 1e9) as u64
    }

    /// Wall-clock time since the Unix epoch as (seconds, nanoseconds).
    pub fn wall_clock(&self) -> (i64, u64) {
        match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos() as u64),
            Err(_) => (0, 0),
        }
    }

    /// `gettimeofday(tv, tz)`: write {sec, usec} (and a zero timezone
    /// record when `tz != 0`); returns 0.
    pub fn write_timeval(&mut self, tv: u64, tz: u64) -> u64 {
        let (sec, nsec) = self.wall_clock();
        if tv != 0 {
            self.memory.write_u64(tv, sec as u64).ok();
            self.memory
                .write_bytes(tv + 8, &((nsec / 1000) as u32).to_le_bytes())
                .ok();
        }
        if tz != 0 {
            self.memory.write_bytes(tz, &[0u8; 8]).ok();
        }
        0
    }

    /// `clock_gettime(clk, tp)`: write {sec, nsec}; returns 0, or -1
    /// (as u64::MAX, errno EINVAL) for an unknown clock id.
    /// Darwin `clockid_t` enum (Libc `sys/_time.h`): REALTIME=0,
    /// MONOTONIC_RAW=4, MONOTONIC_RAW_APPROX=5, MONOTONIC=6,
    /// UPTIME_RAW=8, UPTIME_RAW_APPROX=9, PROCESS_CPUTIME_ID=12,
    /// THREAD_CPUTIME_ID=16. REALTIME is wall time; the monotonic
    /// family uses the load-relative monotonic clock (CPU-time
    /// clocks approximate with the same elapsed base in this
    /// single-threaded model).
    pub fn write_timespec(&mut self, clk: u64, tp: u64) -> u64 {
        if tp == 0 {
            return u64::MAX;
        }
        let (sec, nsec): (i64, u64) = match clk {
            0 => self.wall_clock(),
            4 | 5 | 6 | 8 | 9 | 12 | 16 => {
                let ns = self.mach_time_ns();
                ((ns / 1_000_000_000) as i64, ns % 1_000_000_000)
            }
            _ => {
                let cell = self.errno_ptr();
                self.memory.write_u64(cell, 22).ok(); // EINVAL
                return u64::MAX;
            }
        };
        self.memory.write_u64(tp, sec as u64).ok();
        self.memory.write_u64(tp + 8, nsec).ok();
        0
    }

    /// Sleep the host thread for a guest-requested duration
    /// (`nanosleep`/`usleep` in the single-threaded model).
    pub fn guest_sleep_ns(ns: u64) {
        if ns > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(ns));
        }
    }

    /// `__cxa_guard_acquire` (single-threaded): returns 1 (marking the
    /// guard in-progress by setting its low byte) when initialization
    /// must run, 0 when already initialized or in progress.
    pub fn cxa_guard_acquire(&mut self, guard: u64) -> u64 {
        if self.memory.read_u64(guard).unwrap_or(1) != 0 {
            0
        } else {
            self.memory.write_u64(guard, 1).ok();
            1
        }
    }

    /// `__cxa_guard_release`: mark the guard initialized.
    pub fn cxa_guard_release(&mut self, guard: u64) {
        self.memory.write_u64(guard, 1).ok();
    }

    /// `__cxa_guard_abort`: reset the guard for a later retry.
    pub fn cxa_guard_abort(&mut self, guard: u64) {
        self.memory.write_u64(guard, 0).ok();
    }

    /// `getenv(name)`: pointer to the modelled value string, or NULL
    /// when unset (the guest environment starts empty).
    pub fn guest_getenv(&mut self, name_ptr: u64) -> u64 {
        let name = self.memory.read_cstring(name_ptr).unwrap_or_default();
        match self.darwin.environ.get(&name) {
            Some((_, ptr)) => *ptr,
            None => 0,
        }
    }

    /// `setenv(name, value, overwrite)`: record the variable and
    /// (re)materialize its C string in guest memory.
    pub fn guest_setenv(&mut self, name_ptr: u64, value_ptr: u64, overwrite: u64) -> u64 {
        let name = self.memory.read_cstring(name_ptr).unwrap_or_default();
        if name.is_empty() || name.contains('=') {
            return u64::MAX; // -1 EINVAL
        }
        if self.darwin.environ.contains_key(&name) && overwrite == 0 {
            return 0;
        }
        let value = self.memory.read_cstring(value_ptr).unwrap_or_default();
        let ptr = self.host_malloc(value.len() as u64 + 1);
        if ptr == 0 {
            return u64::MAX;
        }
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.memory.write_bytes(ptr, &bytes).ok();
        self.darwin.environ.insert(name, (value, ptr));
        0
    }

    /// `unsetenv(name)`: remove the variable; returns 0.
    pub fn guest_unsetenv(&mut self, name_ptr: u64) -> u64 {
        let name = self.memory.read_cstring(name_ptr).unwrap_or_default();
        self.darwin.environ.remove(&name);
        0
    }

    /// `os_log_create(subsystem, category)`: an opaque log handle
    /// token; logging itself is discarded in this model.
    pub fn os_log_create(&mut self) -> u64 {
        self.token_object("os_log", 16).unwrap_or(0)
    }

    /// `sysctlbyname(name, oldp, oldlenp)`: size-query semantics.
    /// Returns 0 on success and `u64::MAX` (-1) on error.
    pub fn sysctlbyname(&mut self, name_ptr: u64, oldp: u64, oldlenp: u64) -> u64 {
        let Some(name) = self.memory.read_cstring(name_ptr) else {
            return u64::MAX;
        };
        let mut cpu_arch = self.profile.cpu_arch.as_bytes().to_vec();
        cpu_arch.push(0);
        let mut model = self.profile.product_identifier.as_bytes().to_vec();
        model.push(0);
        let mut osversion = self.profile.os_build.as_bytes().to_vec();
        osversion.push(0);
        let data: Vec<u8> = match name.as_str() {
            "hw.machine" => cpu_arch,
            "hw.model" => model,
            "hw.ncpu" => 8u32.to_le_bytes().to_vec(),
            "hw.memsize" => (8u64 << 30).to_le_bytes().to_vec(),
            "kern.osversion" => osversion,
            _ => return u64::MAX,
        };
        let needed = data.len() as u64;
        let capacity = if oldlenp == 0 {
            needed
        } else {
            match self.memory.read_u64(oldlenp) {
                Ok(v) => v,
                Err(_) => return u64::MAX,
            }
        };
        if oldp == 0 {
            if oldlenp != 0 && self.memory.write_u64(oldlenp, needed).is_err() {
                return u64::MAX;
            }
            return 0;
        }
        if capacity < needed {
            if oldlenp != 0 {
                self.memory.write_u64(oldlenp, needed).ok();
            }
            return u64::MAX;
        }
        if self.memory.write_bytes(oldp, &data).is_err() {
            return u64::MAX;
        }
        if oldlenp != 0 && self.memory.write_u64(oldlenp, needed).is_err() {
            return u64::MAX;
        }
        0
    }

    pub fn cfdata_create(&mut self, bytes_ptr: u64, len: u64) -> Option<u64> {
        let len = usize::try_from(len).ok()?;
        if len > 16 * 1024 * 1024 {
            return None;
        }
        let bytes = self.memory.read_bytes(bytes_ptr, len).ok()?;
        let object = self.token_object("CFData", 16)?;
        self.darwin.cfdata_store.insert(object, bytes);
        Some(object)
    }

    pub fn cfdata_bytes(&self, object: u64) -> Option<&Vec<u8>> {
        self.darwin.cfdata_store.get(&object)
    }

    pub fn cfstring_create_with_cstring(&mut self, cstr_ptr: u64) -> Option<u64> {
        let text = self.memory.read_cstring(cstr_ptr)?;
        let object = self.token_object("CFString", 16)?;
        self.darwin.cfstring_store.insert(object, text);
        Some(object)
    }

    pub fn cfstring_text(&self, object: u64) -> Option<&str> {
        self.darwin.cfstring_store.get(&object).map(String::as_str)
    }

    /// Stable guest pointer to a copy of a CFData's bytes.
    pub fn cfdata_get_byte_ptr(&mut self, object: u64) -> Option<u64> {
        let bytes = self.darwin.cfdata_store.get(&object)?.clone();
        let ptr = self.alloc(bytes.len().max(1) as u64, 8)?;
        self.memory.write_bytes(ptr, &bytes).ok()?;
        Some(ptr)
    }

    pub fn cf_dictionary_create(&mut self) -> Option<u64> {
        let object = self.token_object("CFDictionary", 16)?;
        self.darwin.cf_dictionaries.insert(object, BTreeMap::new());
        Some(object)
    }

    pub fn cf_dictionary_set(&mut self, dict: u64, key: u64, value: u64) {
        if let Some(d) = self.darwin.cf_dictionaries.get_mut(&dict) {
            d.insert(key, value);
        }
    }
}

impl LoadedImage {
    /// Darwin modelled selector dispatch (CFRunLoop/CADisplayLink run-loop integration), extracted from the central objc_msg_send in the Cycle-17 ownership pass. Returns None when no Darwin handler matches.
    #[allow(clippy::too_many_arguments)] // register-shaped ObjC call
    pub(super) fn darwin_msg_send(
        &mut self,
        receiver: u64,
        selector: &str,
        _fp_args: [f64; 4],
        _sret: u64,
        arg2: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Option<u64> {
        Some(match selector {
            "addToRunLoop:forMode:" => {
                self.displaylink_set_active(receiver, true);
                receiver
            }
            "start" => {
                self.displaylink_set_active(receiver, true);
                receiver
            }
            "stop" => {
                self.displaylink_set_active(receiver, false);
                receiver
            }
            "setPaused:" => {
                self.displaylink_set_active(receiver, arg2 & 1 == 0);
                receiver
            }
            _ => return None,
        })
    }
}
