//! Only sample on phase boundaries. No background sampler or per-frame logging.
use std::time::{Duration, Instant};

use super::{AutoScrollOptions, LongShotOutcome, ScrollMode};
use anyhow::Result;
use windows::Win32::System::{
    ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
    SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
    Threading::{
        GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources, GetProcessHandleCount,
    },
};

const TARGET: &str = "orbment::longshot";

fn resources() -> String {
    unsafe {
        let process = GetCurrentProcess();
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let mut stats = PROCESS_MEMORY_COUNTERS_EX {
            cb: size,
            ..Default::default()
        };
        let mut system = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        let mut handles = 0;
        let mut line = String::new();
        use std::fmt::Write;
        if GetProcessMemoryInfo(
            process,
            (&mut stats as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            size,
        )
        .is_ok()
        {
            let _ = write!(
                line,
                "private_kib={} ws_kib={} ",
                stats.PrivateUsage / 1024,
                stats.WorkingSetSize / 1024
            );
        }
        if GlobalMemoryStatusEx(&mut system).is_ok() {
            let _ = write!(
                line,
                "free_ram_mib={} commit_headroom_mib={} ",
                system.ullAvailPhys >> 20,
                system.ullAvailPageFile >> 20
            );
        }
        if GetProcessHandleCount(process, &mut handles).is_ok() {
            let _ = write!(line, "handles={handles} ");
        }
        let _ = write!(
            line,
            "gdi={} user={}",
            GetGuiResources(process, GR_GDIOBJECTS),
            GetGuiResources(process, GR_USEROBJECTS)
        );
        line
    }
}

/// Time the host-side steps too, preserving the original error for the caller.
pub fn host_step<T>(stage: &'static str, run: impl FnOnce() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    let result = run();
    let step_us = start.elapsed().as_micros() as u64;
    match &result {
        Ok(_) => tracing::info!(target: TARGET, stage, step_us, "{}", resources()),
        Err(error) => tracing::warn!(target: TARGET, stage, step_us, "{error:#} | {}", resources()),
    }
    result
}

pub(super) struct Session {
    start: Instant,
    previous: Instant,
    frames: usize,
    matching: Duration,
    first_growth: bool,
}

impl Session {
    pub(super) fn new() -> Self {
        let start = Instant::now();
        Self {
            start,
            previous: start,
            frames: 0,
            matching: Duration::ZERO,
            first_growth: false,
        }
    }
    pub(super) fn begin(&self, options: &AutoScrollOptions, mode: ScrollMode) {
        tracing::info!(target: TARGET, stage="start", ?mode, axis=?options.axis,
            width=options.region.width, height=options.region.height, "{}", resources());
    }
    pub(super) fn mark(&mut self, stage: &'static str) {
        let now = Instant::now();
        tracing::info!(target: TARGET, stage, elapsed_ms=(now-self.start).as_millis() as u64,
            step_us=(now-self.previous).as_micros() as u64, "{}", resources());
        self.previous = now;
    }
    pub(super) fn matched(&mut self, duration: Duration, grew: bool) {
        self.frames += 1;
        self.matching += duration;
        if grew && !self.first_growth {
            self.first_growth = true;
            self.mark("first_growth");
        }
    }
    pub(super) fn finish(&self, result: &Result<LongShotOutcome>) {
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        let match_us = self.matching.as_micros() as u64;
        match result {
            Ok(out) => tracing::info!(target: TARGET, stage="released", action=?out.action,
                elapsed_ms, frames=self.frames, match_us, width=out.image.width, height=out.image.height,
                capacity_kib=out.image.pixels.capacity()/1024, "{}", resources()),
            Err(error) => tracing::warn!(target: TARGET, stage="failed", elapsed_ms,
                frames=self.frames, match_us, "{error:#} | {}", resources()),
        }
    }
}
